//! The emulation thread of ok-emu's shared code (`ok_run::EmuThread`), running OK-FC: the
//! commands of the window, jobs, the battery save, and the barcode card that the console's
//! window code swipes.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ok_run::{Command, DisplayInfo, EmuThread, MovieMode, Shared};
use okfc_emu::{Session, SessionExt};

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn commands_save_load_pause_jobs_and_quit() {
    let rom = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/roms/external/visual/other/nestest.nes");
    if !std::path::Path::new(rom).exists() {
        eprintln!("skipping: {rom} not found (run scripts/fetch-test-roms.sh)");
        return;
    }
    let data = std::env::temp_dir().join(format!("okfc-test-{}", std::process::id()));
    let mut session = Session::new(okfc_emu::EngineKind::Jit, Some(data.clone()));
    session.load_rom(std::path::Path::new(rom)).unwrap();
    let state = session.state_path().unwrap();
    let shared = Shared::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
    let handle = std::thread::spawn(move || emu.run());

    tx.send(Command::FastForward(true)).unwrap();
    wait_until("30 frames", || shared.frames.load(Ordering::Relaxed) >= 30);
    assert!(shared.frame.lock().unwrap().seq >= 30);
    assert_eq!(*shared.title.lock().unwrap(), "nestest [jit]");

    tx.send(Command::SaveState).unwrap();
    wait_until("save", || state.exists());
    tx.send(Command::LoadState).unwrap();
    wait_until("load", || shared.message.lock().unwrap().as_ref().is_some_and(|(m, _)| m == "state loaded"));

    tx.send(Command::TogglePause).unwrap();
    wait_until("pause", || shared.paused.load(Ordering::Relaxed));
    let frozen = shared.frames.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(shared.frames.load(Ordering::Relaxed), frozen, "no frames while paused");

    // Jobs run while paused and can resume execution.
    let (rtx, rrx) = std::sync::mpsc::channel();
    tx.send(Command::Job(Box::new(move |s: &mut Session| {
        let before = s.machine.as_ref().unwrap().nes.bus.ppu.frame;
        s.run_frame().unwrap();
        rtx.send(s.machine.as_ref().unwrap().nes.bus.ppu.frame - before).unwrap();
        s.paused = false;
    })))
    .unwrap();
    assert_eq!(rrx.recv_timeout(Duration::from_secs(10)).unwrap(), 1);
    wait_until("resume", || !shared.paused.load(Ordering::Relaxed));
    wait_until("frames after resume", || shared.frames.load(Ordering::Relaxed) > frozen);

    tx.send(Command::Quit).unwrap();
    handle.join().unwrap();
    assert!(!shared.running.load(Ordering::Relaxed));
    std::fs::remove_dir_all(&data).ok();
}

#[test]
fn jobs_see_the_display_reported_by_the_window() {
    let shared = Shared::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let session = Session::new(okfc_emu::EngineKind::Jit, None);
    let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
    let handle = std::thread::spawn(move || emu.run());
    let info = DisplayInfo {
        device: "Test GPU".into(),
        present_mode: Some("fifo".into()),
        requested_present_mode: "mailbox".into(),
    };
    tx.send(Command::Display(info.clone())).unwrap();
    let (rtx, rrx) = std::sync::mpsc::channel();
    tx.send(Command::Job(Box::new(move |s: &mut Session| rtx.send(s.display.clone()).unwrap()))).unwrap();
    assert_eq!(rrx.recv_timeout(Duration::from_secs(10)).unwrap(), Some(info));
    tx.send(Command::Quit).unwrap();
    handle.join().unwrap();
}

#[test]
fn hotkeys_record_and_replay_the_rom_slot() {
    let dir = std::env::temp_dir().join(format!("okfc-test-movie-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // NROM full of NOPs (the vectors too): it runs frames forever.
    let mut img = b"NES\x1A\x01\x01\x00\x00".to_vec();
    img.resize(16, 0);
    img.resize(16 + 0x4000, 0xEA);
    img.resize(16 + 0x6000, 0);
    let rom = dir.join("nops.nes");
    std::fs::write(&rom, img).unwrap();

    let mut session = Session::new(okfc_emu::EngineKind::Jit, Some(dir.join("data")));
    session.load_rom(&rom).unwrap();
    let slot = session.movie_slot().unwrap();
    let shared = Shared::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
    let handle = std::thread::spawn(move || emu.run());
    let movie = || *shared.movie.lock().unwrap();
    let message = || shared.message.lock().unwrap().as_ref().map(|(m, _)| m.clone()).unwrap_or_default();

    tx.send(Command::FastForward(true)).unwrap();
    tx.send(Command::ToggleRecord).unwrap();
    wait_until("recording", || movie().is_some_and(|m| m.mode == MovieMode::Recording && m.frames >= 20));
    assert!(!shared.core.barcode_reader.load(Ordering::Relaxed), "NROM has no barcode reader");
    tx.send(Command::ToggleRecord).unwrap();
    wait_until("recording saved", || message().starts_with("recording saved"));
    assert!(movie().is_none());
    let frames = okfc_emu::movie::Movie::read(&slot).unwrap().frames.len() as u64;
    assert!(frames >= 20);

    tx.send(Command::TogglePause).unwrap();
    tx.send(Command::TogglePlay).unwrap();
    wait_until("replay finished", || message().starts_with("replay finished"));
    assert!(shared.paused.load(Ordering::Relaxed), "paused at the end");
    assert!(movie().is_none());

    // F7 again replays the same movie, and a second F7 stops it.
    tx.send(Command::FastForward(false)).unwrap();
    tx.send(Command::TogglePlay).unwrap();
    wait_until("replaying", || movie().is_some_and(|m| m.mode == MovieMode::Playing && m.frames == frames));
    tx.send(Command::TogglePlay).unwrap();
    wait_until("replay stopped", || message().starts_with("replay stopped"));
    assert!(!shared.paused.load(Ordering::Relaxed), "the player has control");

    tx.send(Command::Quit).unwrap();
    handle.join().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn quitting_writes_the_battery_save() {
    let dir = std::env::temp_dir().join(format!("okfc-test-battery-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // MMC1 with 8 KiB of battery-backed PRG-RAM; $C000: LDA #$5A; STA $6000; JMP $C005.
    let mut img = vec![b'N', b'E', b'S', 0x1A, 2, 0, 0x12, 0x08, 0, 0, 0x70, 0x07, 0, 0, 0, 0];
    let mut prg = vec![0xEA; 0x8000];
    prg[0x4000..0x4008].copy_from_slice(&[0xA9, 0x5A, 0x8D, 0x00, 0x60, 0x4C, 0x05, 0xC0]);
    prg[0x7FFA..].copy_from_slice(&[0x05, 0xC0, 0x00, 0xC0, 0x05, 0xC0]);
    img.extend(prg);
    let rom = dir.join("battery.nes");
    std::fs::write(&rom, img).unwrap();

    let mut session = Session::new(okfc_emu::EngineKind::Jit, Some(dir.join("data")));
    session.load_rom(&rom).unwrap();
    let sav = session.battery_path().unwrap();
    let shared = Shared::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
    let handle = std::thread::spawn(move || emu.run());
    tx.send(Command::FastForward(true)).unwrap();
    wait_until("2 frames", || shared.frames.load(Ordering::Relaxed) >= 2);
    tx.send(Command::Quit).unwrap();
    handle.join().unwrap();
    assert_eq!(std::fs::read(&sav).unwrap()[0], 0x5A);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_hold_keeps_back_the_frame_that_takes_a_swiped_card() {
    let dir = std::env::temp_dir().join(format!("okfc-test-barcode-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // NES 2.0 mapper 157 (the Datach) with 8 KiB of CHR-RAM, full of NOPs.
    let mut img = b"NES\x1A\x01\x00\xD0\x98\x00\x00\x00\x07".to_vec();
    img.resize(16, 0);
    img.resize(16 + 0x4000, 0xEA);
    let rom = dir.join("datach.nes");
    std::fs::write(&rom, img).unwrap();

    let mut session = Session::new(okfc_emu::EngineKind::Jit, Some(dir.join("data")));
    session.load_rom(&rom).unwrap();
    let shared = Shared::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
    let handle = std::thread::spawn(move || emu.run());
    let message = || shared.message.lock().unwrap().as_ref().map(|(m, _)| m.clone()).unwrap_or_default();
    // What the emulation thread sees, once it has handled the commands sent before.
    let ask = |f: fn(&mut Session) -> (Option<String>, Option<String>)| {
        let (rtx, rrx) = std::sync::mpsc::channel();
        tx.send(Command::Job(Box::new(move |s: &mut Session| rtx.send(f(s)).unwrap()))).unwrap();
        rrx.recv_timeout(Duration::from_secs(10)).unwrap()
    };
    let cards = |s: &mut Session| {
        let reader = s.machine.as_ref().unwrap().nes.bus.mapper.barcode_reader().unwrap();
        (s.pending_swipe().map(str::to_owned), reader.swipe_state().map(|c| c.code.clone()))
    };

    wait_until("a frame", || shared.frames.load(Ordering::Relaxed) >= 1);
    assert!(shared.core.barcode_reader.load(Ordering::Relaxed));
    tx.send(Command::Hold(true)).unwrap();
    ask(cards);
    let held = shared.frames.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(shared.frames.load(Ordering::Relaxed), held, "no frames while held");

    tx.send(okfc::ui::swipe(shared.clone(), "73513537".into())).unwrap();
    assert_eq!(ask(cards), (Some("73513537".into()), None), "the card waits for the next frame");
    assert_eq!(message(), "barcode card 73513537 swiped");
    tx.send(Command::Hold(false)).unwrap();
    wait_until("frames after the hold", || shared.frames.load(Ordering::Relaxed) > held);
    assert_eq!(ask(cards), (None, Some("73513537".into())));

    tx.send(Command::Quit).unwrap();
    handle.join().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}
