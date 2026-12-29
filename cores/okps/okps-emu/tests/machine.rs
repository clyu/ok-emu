//! OK-PS as a machine of ok-emu: files, memory cards through power cycles, save states, pictures,
//! sound, discs and engines.

mod common;

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use common::{COUNTER, count, word};
use ok_api::{Machine, Work as _};
use okps_core::arena::RAM_SIZE;
use okps_core::asm::{Asm, reg::*};
use okps_core::bus::ROM_SIZE;
use okps_core::cdrom::Region;
use okps_core::exe::HEADER;
use okps_core::memcard;
use okps_emu::work::Work;
use okps_emu::{Bios, Config, DriveEvent, Emulator, EngineKind};

/// A directory of its own for the files of a test, which goes with it.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("okps-emu-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str, contents: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// The file of a program for `area`.
fn exe(build: impl FnOnce(&mut Asm), area: &str) -> Vec<u8> {
    let program = common::program(build).0;
    let mut file = vec![0; HEADER];
    file[..8].copy_from_slice(b"PS-X EXE");
    for (at, v) in [(0x10, program.header.pc), (0x18, program.header.address), (0x1C, program.header.size)] {
        file[at..][..4].copy_from_slice(&v.to_le_bytes());
    }
    let license = format!("Sony Computer Entertainment Inc. for {area} area");
    file[0x4C..][..license.len()].copy_from_slice(license.as_bytes());
    file.extend(program.code);
    file
}

fn load(path: &Path, config: &Config) -> Emulator {
    Emulator::load(path, &Config { bios: Bios::Replacement, ..config.clone() }).unwrap()
}

fn run(emu: &mut Emulator, frames: u32) {
    (0..frames).for_each(|_| Machine::run_frame(emu).unwrap());
}

#[test]
fn a_program_names_its_region_and_takes_cards() {
    let dir = Dir::new();
    let pal = |a: &mut Asm| {
        a.lui(S0, 0x1F80).li(T0, 0x0800_0009).sw(T0, 0x1814, S0);
        count(a);
    };
    let path = dir.file("test.exe", &exe(pal, "Europe"));
    let mut emu = load(&path, &Config { cards: 2, ..Config::default() });
    run(&mut emu, 5);
    assert_eq!(emu.ps.region(), Region::Europe);
    assert!((emu.frame_rate() - 49.75).abs() < 0.01, "{}", emu.frame_rate());
    assert!(word(&emu, COUNTER) >= 3);
    let mut cards = Machine::battery(&emu);
    assert_eq!((cards.len(), &cards[..2], &cards[memcard::SIZE..][..2]), (2 * memcard::SIZE, &b"MC"[..], &b"MC"[..]));
    cards[memcard::SIZE + 5] = 0x77;
    Machine::load_battery(&mut emu, &cards);
    Machine::reset(&mut emu, true);
    assert!(Machine::battery(&emu) == cards);
    let mut one = load(&path, &Config::default());
    Machine::load_battery(&mut one, &cards);
    assert!(Machine::battery(&one) == cards, "a card that is not plugged in keeps what it has");
    assert_eq!((emu.ps.bus.gpu.frames, Machine::frames_run(&emu)), (0, 5), "the frames run only grow");
    run(&mut emu, 5);
    assert!(word(&emu, COUNTER) >= 3, "it started again");
    Machine::reset(&mut emu, false);
    run(&mut emu, 5);
    assert!((3..6).contains(&word(&emu, COUNTER)), "and with the reset button");
    let config = Config { region: Some(Region::Japan), ..Config::default() };
    assert_eq!(load(&path, &config).ps.region(), Region::Japan);
    assert!(Emulator::load(&dir.file("no.exe", b"MZ"), &Config::default()).is_err());
}

#[test]
fn states_pictures_and_sound() {
    for engine in [EngineKind::Interp, EngineKind::Jit] {
        let mut emu = common::emulator_with(common::program(count).0, engine);
        run(&mut emu, 3);
        let state = Machine::save_state(&emu);
        run(&mut emu, 2);
        let after = Machine::save_state(&emu);
        Machine::load_state(&mut emu, &state).unwrap();
        run(&mut emu, 2);
        assert!(Machine::save_state(&emu) == after, "the frames after a state run alike");
        assert!(Machine::load_state(&mut emu, &state[..100]).is_err());

        assert!(Emulator::video().allows(emu.picture()));
        emu.take_audio();
        run(&mut emu, 30);
        let samples = emu.take_audio().len() as f64 / 2.0;
        let expected = 30.0 / emu.frame_rate() * 44100.0;
        assert!((samples - expected).abs() < 10.0, "{samples} samples, not {expected}");
        assert_eq!(emu.rom_id().len(), 40);
    }
}

/// The GPU's modes, each with the size of its pictures.
#[test]
fn pictures_have_the_size_that_a_program_sets() {
    for (mode, size, deep) in [
        (0x00, (256, 240), false),
        (0x01, (320, 240), false),
        (0x02, (512, 240), false),
        (0x27, (640, 480), false),
        (0x40, (368, 240), false),
        (0x09, (320, 288), false),
        (0x2F, (640, 576), false),
        (0x13, (640, 240), true),
    ] {
        let mut emu = common::emulator(|a| {
            a.lui(S0, 0x1F80).li(T0, 0x0800_0000 | mode).sw(T0, 0x1814, S0).label("end").b("end").nop();
        });
        run(&mut emu, 4);
        let picture = emu.picture();
        assert_eq!(((picture.width, picture.height), picture.deep), (size, deep), "mode ${mode:02X}");
        assert!(Emulator::video().allows(picture));
    }
}

#[test]
fn both_engines_run_alike() {
    let [mut interp, mut jit] =
        [EngineKind::Interp, EngineKind::Jit].map(|engine| common::emulator_with(common::program(count).0, engine));
    assert_eq!((Machine::engine(&interp), Machine::engine(&jit)), ("interpreter", "jit"));
    for _ in 0..8 {
        interp.run_frame();
        jit.run_frame();
        assert!(interp.save_state() == jit.save_state());
    }
}

#[test]
fn discs_go_in_and_out() {
    let dir = Dir::new();
    dir.file("a.iso", &vec![1; 2048 * 40]);
    dir.file("b.iso", &vec![2; 2048 * 40]);
    let mut emu = load(&dir.file("game.m3u", b"a.iso\nb.iso\n"), &Config::default());
    let inside = |emu: &Emulator| emu.ps.discs().1;
    assert_eq!(inside(&emu), Some(0));
    assert!(emu.accepts(&DriveEvent::Insert(2)).is_err() && emu.accepts(&DriveEvent::Insert(1)).is_ok());
    let mut other = load(&dir.0.join("game.m3u"), &Config::default());
    for (event, disc) in [
        (DriveEvent::Open, None),
        (DriveEvent::Next, Some(1)),
        (DriveEvent::Open, None),
        (DriveEvent::Next, Some(0)),
        (DriveEvent::Insert(1), Some(1)),
    ] {
        emu.deliver(event);
        assert_eq!(inside(&emu), disc, "{event:?}");
        run(&mut emu, 2);
        // A state says what is in the drive.
        other.load_state(&emu.save_state()).unwrap();
        assert_eq!(inside(&other), disc);
        assert!(other.save_state() == emu.save_state());
    }
    let program = load(&dir.file("test.exe", &exe(count, "Japan")), &Config::default());
    assert!(program.accepts(&DriveEvent::Open).is_err(), "it has no disc");
}

#[test]
fn a_bios_runs_without_a_disc() {
    let dir = Dir::new();
    let mut rom = vec![0; ROM_SIZE];
    // It counts in RAM.
    let mut a = Asm::new(0xBFC0_0000);
    a.li(S1, COUNTER).label("again").addiu(T0, T0, 1).b("again").sw(T0, 0, S1);
    for (at, word) in rom.chunks_exact_mut(4).zip(a.finish().0) {
        at.copy_from_slice(&word.to_le_bytes());
    }
    rom[0x108..][..4].copy_from_slice(b"Sony");
    let version = b"System ROM Version 4.1 12/16/97 E";
    rom[0x7FF32..][..version.len()].copy_from_slice(version);
    let path = dir.file("a.bin", &rom);
    // Whatever BIOS games are to have.
    for bios in [Bios::Search, Bios::Replacement, Bios::File(path.clone())] {
        let mut emu = Emulator::load(&path, &Config { bios, ..Config::default() }).unwrap();
        assert!(!emu.ps.bus.has_replacement());
        assert_eq!((emu.ps.region(), emu.ps.discs().0.len()), (Region::Europe, 0));
        run(&mut emu, 2);
        assert!(word(&emu, COUNTER) > 1000);
        assert_ne!(emu.rom_id(), "0".repeat(40));
        assert_eq!(Machine::battery(&emu).len(), memcard::SIZE);
        assert!(emu.accepts(&DriveEvent::Open).is_err(), "there is no disc to put in afterwards");
        Machine::reset(&mut emu, true);
        run(&mut emu, 2);
        assert!(word(&emu, COUNTER) > 1000, "it started again");
    }
}

#[test]
fn what_a_program_prints_is_kept() {
    let mut emu = common::emulator(|a| {
        for c in *b"Hi\n" {
            a.li(A0, c.into()).li(T2, 0xA0).jalr(RA, T2).li(T1, 0x3C);
        }
        a.label("end").b("end").nop();
    });
    run(&mut emu, 2);
    assert!(emu.output().ends_with("Hi\n"), "{:?}", emu.output());
    let printed = emu.output().to_owned();
    run(&mut emu, 2);
    assert_eq!(emu.output(), printed, "it is taken once");
}

/// The counts of the work only grow, which bench takes each frame's from.
#[test]
fn power_cycles_and_state_loads_set_no_count_back() {
    for engine in [EngineKind::Interp, EngineKind::Jit] {
        let mut emu = common::emulator_with(common::program(count).0, engine);
        run(&mut emu, 3);
        let state = emu.save_state();
        for change in [
            Box::new(|_: &mut Emulator| ()) as Box<dyn Fn(&mut Emulator)>,
            Box::new(|emu: &mut Emulator| emu.power_cycle().unwrap()),
            Box::new(move |emu: &mut Emulator| emu.load_state(&state).unwrap()),
        ] {
            let (before, frames) = (Work::of(&emu), emu.frames_run());
            change(&mut emu);
            run(&mut emu, 1);
            assert_eq!(emu.frames_run(), frames + 1);
            let cycles = Work::of(&emu).since(before).cycles();
            assert!((400_000..570_000).contains(&cycles), "{cycles}");
        }
    }
}

/// The pages that the kernel has mapped for this thread when it first used them.
#[cfg(target_os = "linux")]
fn faults() -> u64 {
    let stat = std::fs::read_to_string("/proc/thread-self/stat").unwrap();
    // The thread's name, in parentheses, may have spaces.
    let (_, fields) = stat.rsplit_once(") ").unwrap();
    fields.split(' ').nth(7).unwrap().parse().unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn memory_is_ready_before_the_first_frame() {
    if let Err(e) = ok_vmem::populate(&mut [0u8]) {
        eprintln!("skipping: the kernel does not populate pages ({e})");
        return;
    }
    let mut emu = common::emulator(count);
    let bus = &mut emu.ps.bus;
    // SAFETY: RAM is mapped there, as programs have it, and nothing else uses it meanwhile.
    let view = unsafe { std::slice::from_raw_parts_mut(bus.arena.base().add(0x8000_0000), RAM_SIZE) };
    let write = |halfwords: &mut [u16]| halfwords.iter_mut().step_by(1 << 10).for_each(|v| *v = black_box(1));
    let before = faults();
    view.iter_mut().step_by(1 << 11).for_each(|v| *v = black_box(1));
    let in_view = faults();
    bus.arena.ram_mut().iter_mut().step_by(1 << 11).for_each(|v| *v = black_box(1));
    let in_ram = faults();
    write(&mut bus.gpu.vram[..]);
    let in_vram = faults();
    write(&mut bus.spu.ram_mut()[..]);
    let in_sound = faults();
    let faults = [in_view - before, in_ram - in_view, in_vram - in_ram, in_sound - in_vram];
    assert!(faults.iter().all(|&n| n < 20), "{faults:?}");
}
