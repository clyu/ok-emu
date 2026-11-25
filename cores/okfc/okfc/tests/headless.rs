//! Headless runs of ok-emu's shared code (`ok_run::headless`) with OK-FC: what `--press`
//! takes, and what a power cycle keeps.

use ok_run::headless::{HeadlessOptions, Press, parse_press, run};
use okfc_core::input::buttons;
use okfc_emu::movie::Barcode;
use okfc_emu::{Emulator, EngineKind, Session};

type NesPress = Press<[u8; 2], Barcode>;

fn press(s: &str) -> Result<NesPress, String> {
    parse_press::<Emulator>(s)
}

#[test]
fn press_syntax() {
    assert_eq!(press("start@60"), Ok(Press::Hold { input: [buttons::START, 0], first: 60, last: 64 }));
    assert_eq!(
        press("A+Right@10-20"),
        Ok(Press::Hold { input: [buttons::A | buttons::RIGHT, 0], first: 10, last: 20 })
    );
    assert_eq!(press("power@7400"), Ok(Press::Reset { frame: 7400, hard: true }));
    assert_eq!(press("Reset@9"), Ok(Press::Reset { frame: 9, hard: false }));
    assert_eq!(press("barcode:7351353@120"), Ok(Press::Event { frame: 120, event: Barcode::new("73513537").unwrap() }));
    assert!(press("barcode:123@1").is_err(), "not an EAN-13 or EAN-8 number");
    assert!(press("power@10-20").is_err());
    assert!(press("a+power@10").is_err());
    assert!(press("start").is_err());
    assert!(press("x@1").is_err());
    assert!(press("a@5-1").is_err());
}

#[test]
fn a_power_cycle_keeps_the_battery_saves() {
    let dir = std::env::temp_dir().join(format!("okfc-test-power-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // MMC1 with 8 KiB of battery-backed PRG-RAM; $C000: INC $6000; JMP $C003 counts the
    // times the console started.
    let mut img = vec![b'N', b'E', b'S', 0x1A, 2, 0, 0x12, 0x08, 0, 0, 0x70, 0x07, 0, 0, 0, 0];
    let mut prg = vec![0xEA; 0x8000];
    prg[0x4000..0x4006].copy_from_slice(&[0xEE, 0x00, 0x60, 0x4C, 0x03, 0xC0]);
    prg[0x7FFA..].copy_from_slice(&[0x03, 0xC0, 0x00, 0xC0, 0x03, 0xC0]);
    img.extend(prg);
    let rom = dir.join("battery.nes");
    std::fs::write(&rom, img).unwrap();

    let started = |presses: Vec<NesPress>| {
        let mut session = Session::new(EngineKind::Jit, None);
        session.load_rom(&rom).unwrap();
        let opts = HeadlessOptions { frames: 4, screenshot: None, wav: None, presses, hash: false };
        run(&mut session, &opts).unwrap();
        session.machine().unwrap().nes.battery_ram()[0]
    };
    assert_eq!(started(vec![]), 1);
    assert_eq!(started(vec![Press::Reset { frame: 2, hard: true }]), 2);
    assert_eq!(started(vec![Press::Reset { frame: 1, hard: false }, Press::Reset { frame: 3, hard: true }]), 3);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_card_needs_a_reader() {
    let dir = std::env::temp_dir().join(format!("okfc-test-card-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // NROM full of NOPs: no barcode reader.
    let mut img = b"NES\x1A\x01\x01\x00\x00".to_vec();
    img.resize(16, 0);
    img.resize(16 + 0x4000, 0xEA);
    img.resize(16 + 0x6000, 0);
    let rom = dir.join("nops.nes");
    std::fs::write(&rom, img).unwrap();
    let mut session = Session::new(EngineKind::Jit, None);
    session.load_rom(&rom).unwrap();
    let presses = vec![press("barcode:73513537@1").unwrap()];
    let opts = HeadlessOptions { frames: 4, screenshot: None, wav: None, presses, hash: false };
    assert!(run(&mut session, &opts).is_err(), "the run stops at the card nothing can read");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn screenshots_are_new_files() {
    let dir = std::env::temp_dir().join(format!("okfc-test-shot-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // NROM full of NOPs.
    let mut img = b"NES\x1A\x01\x01\x00\x00".to_vec();
    img.resize(16, 0);
    img.resize(16 + 0x4000, 0xEA);
    img.resize(16 + 0x6000, 0);
    let rom = dir.join("nops.nes");
    std::fs::write(&rom, img).unwrap();
    let data = dir.join("data");

    let mut session = Session::new(EngineKind::Jit, Some(data.clone()));
    assert!(session.save_screenshot_at("20261125-143502").is_err(), "no ROM, no picture");
    session.load_rom(&rom).unwrap();
    let first = session.save_screenshot_at("20261125-143502").unwrap();
    let second = session.save_screenshot_at("20261125-143502").unwrap();
    let later = session.save_screenshot().unwrap();
    assert_eq!(first, data.join("screenshots/nops-20261125-143502.png"));
    assert_eq!(second, data.join("screenshots/nops-20261125-143502-2.png"), "the first is kept");
    assert!(later.starts_with(data.join("screenshots")) && later.to_string_lossy().ends_with(".png"));
    for path in [&first, &second, &later] {
        let png = std::fs::read(path).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "{}", path.display());
        assert_eq!(&png[16..24], [0, 0, 1, 0, 0, 0, 0, 0xF0], "256x240, the whole picture");
    }

    let mut none = Session::new(EngineKind::Jit, None);
    none.load_rom(&rom).unwrap();
    assert!(none.save_screenshot().is_err(), "nowhere to keep it");
    std::fs::remove_dir_all(&dir).ok();
}
