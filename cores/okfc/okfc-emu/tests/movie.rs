//! Input movies: recording and playing them back through a session.

use std::path::{Path, PathBuf};

use okfc_core::input::buttons;
use okfc_emu::{BreakKind, EngineKind, MovieMode, Outcome, Session, SessionExt, Stop};

/// An empty directory for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("okfc-movie-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Address of the controller-reading loop in [`input_log_rom`].
const READ_LOOP: u16 = 0xC020;

/// Writes an NROM ROM whose NMI handler reads both controllers and appends the bytes to
/// logs at $0300 (controller 1) and $0400 (controller 2), indexed by $03. RAM then depends
/// on the input of every frame, and on when resets and power cycles happened.
fn input_log_rom(dir: &Path) -> PathBuf {
    let mut prg = vec![0xEA; 0x4000];
    #[rustfmt::skip]
    let code: &[u8] = &[
        // $C000 reset: wait for two vblanks, enable NMI, idle.
        0x78, 0xD8, 0x2C, 0x02, 0x20, 0x10, 0xFB, 0x2C, 0x02, 0x20, 0x10, 0xFB,
        0xA9, 0x80, 0x8D, 0x00, 0x20, 0x4C, 0x11, 0xC0,
        // $C014 NMI: strobe, then read 8 bits from each port into $01 and $02.
        0xA9, 0x01, 0x8D, 0x16, 0x40, 0xA9, 0x00, 0x8D, 0x16, 0x40, 0xA2, 0x08,
        // $C020: LDA $4016; LSR; ROL $01; LDA $4017; LSR; ROL $02; DEX; BNE $C020
        0xAD, 0x16, 0x40, 0x4A, 0x26, 0x01, 0xAD, 0x17, 0x40, 0x4A, 0x26, 0x02, 0xCA, 0xD0, 0xF1,
        // LDX $03; LDA $01; STA $0300,X; LDA $02; STA $0400,X; INC $03; RTI
        0xA6, 0x03, 0xA5, 0x01, 0x9D, 0x00, 0x03, 0xA5, 0x02, 0x9D, 0x00, 0x04, 0xE6, 0x03, 0x40,
    ];
    prg[..code.len()].copy_from_slice(code);
    prg[0x3FFA..].copy_from_slice(&[0x14, 0xC0, 0x00, 0xC0, 0x11, 0xC0]);
    let mut img = b"NES\x1A\x01\x01\x00\x00".to_vec();
    img.resize(16, 0);
    img.extend(prg);
    img.resize(img.len() + 0x2000, 0);
    let rom = dir.join("input-log.nes");
    std::fs::write(&rom, img).unwrap();
    rom
}

/// What playback has to reproduce: RAM, CPU cycles and the picture.
fn snapshot(s: &Session) -> (Vec<u8>, u64, Vec<u16>) {
    let emu = s.machine.as_ref().unwrap();
    let ram = (0..0x800u16).map(|a| emu.nes.bus.peek(a)).collect();
    (ram, emu.nes.cycles(), emu.nes.frame_buffer().to_vec())
}

#[test]
fn playback_reproduces_the_recording() {
    let dir = scratch("replay");
    let rom = input_log_rom(&dir);
    let movie = dir.join("run.okmv");
    let mut s = Session::new(EngineKind::Jit, None);
    s.load_rom(&rom).unwrap();
    for _ in 0..5 {
        s.run_frame().unwrap();
    }

    s.start_recording(&movie).unwrap();
    for i in 0u64..120 {
        s.local = [(i * 37 % 256) as u8, (i * 11 % 256) as u8];
        match i {
            // A power cycle clears RAM, so the reset comes after it to leave a trace.
            40 => s.reset(true).unwrap(),
            70 => s.reset(false).unwrap(),
            // Remote input is recorded too.
            80 => s.hold_buttons(1, buttons::START, Some(3)),
            _ => {}
        }
        if i == 90 {
            // A breakpoint stops inside the frame; changing the input before finishing it
            // must not change what the frame sees.
            let id = s.machine().unwrap().add_breakpoint(BreakKind::Exec, READ_LOOP, READ_LOOP, None).unwrap();
            assert!(matches!(s.run_frame().unwrap(), Outcome::Stopped(Stop::Break(_))));
            s.machine().unwrap().remove_breakpoint(id);
            s.local = [0xFF, 0xFF];
        }
        if i == 50 {
            // A power cycle inside a frame ends it: the frame from power-on is a frame of the
            // movie of its own, one more than the loop runs.
            let id = s.machine().unwrap().add_breakpoint(BreakKind::Exec, READ_LOOP, READ_LOOP, None).unwrap();
            assert!(matches!(s.run_frame().unwrap(), Outcome::Stopped(Stop::Break(_))));
            s.machine().unwrap().remove_breakpoint(id);
            s.reset(true).unwrap();
        }
        assert_eq!(s.run_frame().unwrap(), Outcome::Frame);
    }
    let status = s.stop_movie().unwrap().unwrap();
    assert_eq!((status.mode, status.frames), (MovieMode::Recording, 121));
    let recorded = snapshot(&s);
    assert_ne!(recorded.0[0x300..0x400], [0; 0x100], "the ROM logged the input");

    // Play something else first, then the movie: its start state and input take over, and
    // live input is ignored.
    for _ in 0..30 {
        s.local = [buttons::A, buttons::B];
        s.run_frame().unwrap();
    }
    let p = s.start_playback(&movie).unwrap();
    assert_eq!(p.frames, 121);
    assert!(p.cheats_match);
    let mut frames = 0;
    loop {
        match s.run_frame().unwrap() {
            Outcome::Frame => frames += 1,
            Outcome::MovieEnd => break,
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(s.movie_status().unwrap().frame, frames);
    }
    assert_eq!(frames, 121);
    assert!(s.paused, "playback pauses at its end");
    assert_eq!(s.last_stop, Some(Outcome::MovieEnd));
    assert!(s.movie_status().is_none());
    assert!(snapshot(&s) == recorded, "playback diverged from the recording");

    // Afterwards the controllers drive the game again.
    s.local = [buttons::A, 0];
    assert_eq!(s.run_frame().unwrap(), Outcome::Frame);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn playback_checks_the_rom_and_stops_on_state_loads() {
    let dir = scratch("checks");
    let rom = input_log_rom(&dir);
    let movie = dir.join("run.okmv");
    let mut s = Session::new(EngineKind::Interp, None);
    s.load_rom(&rom).unwrap();
    s.start_recording(&movie).unwrap();
    for _ in 0..10 {
        s.run_frame().unwrap();
    }
    let state = s.machine().unwrap().save_state();
    // Loading a state ends the recording with what it has.
    s.load_state(&state).unwrap();
    assert!(s.movie_status().is_none());

    s.start_playback(&movie).unwrap();
    s.run_frame().unwrap();
    s.reset(false).unwrap();
    assert!(s.movie_status().is_none(), "a reset the movie did not do ends playback");

    let other = dir.join("other.nes");
    let mut img = std::fs::read(&rom).unwrap();
    img[16] = 0x00;
    std::fs::write(&other, img).unwrap();
    s.load_rom(&other).unwrap();
    let err = s.start_playback(&movie).unwrap_err().to_string();
    assert!(err.contains("another ROM"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Address of the sensor-polling loop in [`barcode_log_rom`].
const POLL_LOOP: u16 = 0xC005;

/// Writes a Datach (mapper 157) ROM whose main loop polls the barcode reader (bit 3 of
/// $6000) and logs at $0300 how many polls each level lasted, as the games time the bars. RAM
/// then depends on the cycle at which every card was swiped.
fn barcode_log_rom(dir: &Path) -> PathBuf {
    let mut prg = vec![0xEA; 0x4000];
    #[rustfmt::skip]
    let code: &[u8] = &[
        0x78, 0xA0, 0x00,                 // C000 SEI LDY #0
        0xA2, 0x00,                       // C003 LDX #0
        0xAD, 0x00, 0x60, 0x29, 0x08,     // C005 LDA $6000 AND #8
        0xC5, 0x10, 0xD0, 0x05,           // C00A CMP $10 BNE $C013
        0xE8, 0xD0, 0xF4, 0xF0, 0xF0,     // C00E INX BNE $C005 BEQ $C003
        0x85, 0x10, 0x8A,                 // C013 STA $10 TXA
        0x99, 0x00, 0x03, 0xC8,           // C016 STA $0300,Y INY
        0x4C, 0x03, 0xC0,                 // C01A JMP $C003
        0x40,                             // C01D RTI
    ];
    prg[..code.len()].copy_from_slice(code);
    prg[0x3FFA..].copy_from_slice(&[0x1D, 0xC0, 0x00, 0xC0, 0x1D, 0xC0]);
    // NES 2.0 mapper $9D with 8 KiB of CHR-RAM.
    let mut img = b"NES\x1A\x01\x00\xD0\x98\x00\x00\x00\x07".to_vec();
    img.resize(16, 0);
    img.extend(prg);
    let rom = dir.join("barcode-log.nes");
    std::fs::write(&rom, img).unwrap();
    rom
}

#[test]
fn barcode_cards_play_back() {
    let dir = scratch("barcode");
    let rom = barcode_log_rom(&dir);
    let movie = dir.join("cards.okmv");
    let mut s = Session::new(EngineKind::Jit, None);
    s.load_rom(&rom).unwrap();
    s.run_frame().unwrap();
    s.start_recording(&movie).unwrap();
    for i in 0u64..40 {
        match i {
            2 => assert_eq!(s.swipe_barcode("400638133393").unwrap(), "4006381333931"),
            // Swiped before a power cycle in the same frame: the card comes after it.
            12 => {
                s.swipe_barcode("73513537").unwrap();
                s.reset(true).unwrap();
            }
            25 => {
                // Stopped inside a frame: the card waits for the next one, in the recording
                // as in playback.
                let id = s.machine().unwrap().add_breakpoint(BreakKind::Exec, POLL_LOOP, POLL_LOOP, None).unwrap();
                assert!(matches!(s.run_frame().unwrap(), Outcome::Stopped(Stop::Break(_))));
                s.machine().unwrap().remove_breakpoint(id);
                s.swipe_barcode("4006381333931").unwrap();
                assert_eq!(s.pending_swipe(), Some("4006381333931"));
            }
            _ => {}
        }
        assert_eq!(s.run_frame().unwrap(), Outcome::Frame);
    }
    s.stop_movie().unwrap();
    let recorded = snapshot(&s);
    let logged = recorded.0[0x300..0x400].iter().filter(|&&n| n != 0).count();
    assert!(logged > 60, "the ROM logged the bars: {logged} runs");

    s.start_playback(&movie).unwrap();
    while s.run_frame().unwrap() != Outcome::MovieEnd {}
    assert!(snapshot(&s) == recorded, "playback diverged from the recording");

    // A card the movie did not swipe ends playback; boards without a reader refuse cards.
    s.start_playback(&movie).unwrap();
    s.run_frame().unwrap();
    s.swipe_barcode("73513537").unwrap();
    assert!(s.movie_status().is_none());
    assert!(s.swipe_barcode("12345").is_err(), "not an EAN-13 or EAN-8 number");
    s.load_rom(&input_log_rom(&dir)).unwrap();
    let err = s.swipe_barcode("73513537").unwrap_err().to_string();
    assert!(err.contains("no barcode reader"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}
