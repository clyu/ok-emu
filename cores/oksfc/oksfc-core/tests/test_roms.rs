//! Test ROMs that show their results as text on a background, the low byte of each tilemap
//! entry an ASCII character: gilyon's cputest and spctest ("Success", or "Failed" with the
//! failing test's number) and PeterLemon's CPUTest (PASS or FAIL per test) on BG1, Overload's
//! cx4test (PASS or FAIL per check) on BG3. scripts/fetch-test-roms.sh fetches them; without
//! them the tests print "skipping" and pass.

use std::path::{Path, PathBuf};

use oksfc_core::Snes;
use oksfc_core::cart::Cartridge;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external")
}

/// The console with the ROM at `path` (relative to the external ROMs), `None` if it is not
/// there.
fn console(path: &str) -> Option<Snes> {
    let path = dir().join(path);
    if !path.exists() {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", path.display());
        return None;
    }
    let cart = Cartridge::load(&path, &[]).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    Some(Snes::new(&cart, None).unwrap())
}

/// The 32 rows of 32 characters of the tilemap at word `map`.
fn screen(snes: &Snes, map: usize) -> Vec<String> {
    let vram = &snes.bus.ppu.vram;
    let ch = |w: u16| match w as u8 {
        c @ 0x20..0x7F => char::from(c),
        _ => ' ',
    };
    (0..32).map(|row| (0..32).map(|col| ch(vram[(map + row * 32 + col) & 0x7FFF])).collect()).collect()
}

/// Run frames until `done` says the screen shows the end, up to `frames`; the last screen.
fn run(snes: &mut Snes, map: usize, frames: u32, done: impl Fn(&str) -> bool) -> String {
    let mut text = String::new();
    for _ in 0..frames {
        snes.run_frame();
        text = screen(snes, map).join("\n");
        if done(&text) {
            break;
        }
    }
    text
}

/// gilyon's tests: tilemap at word 0, "Success" or "Failed" at row 1.
fn gilyon(rom: &str, frames: u32) {
    let Some(mut snes) = console(&format!("gilyon/{rom}")) else { return };
    let text = run(&mut snes, 0, frames, |t| t.contains("Success") || t.contains("Failed"));
    assert!(text.contains("Success"), "{rom}:\n{text}");
}

#[test]
fn gilyon_cputest_full() {
    gilyon("cputest-full.sfc", 3000);
}

#[test]
fn gilyon_cputest_basic() {
    gilyon("cputest-basic.sfc", 3000);
}

#[test]
fn gilyon_spctest() {
    gilyon("spctest.sfc", 3000);
}

/// PeterLemon's tests and the PASS each prints when all its tests pass.
const LEMON: &[(&str, usize)] = &[
    ("CPUADC", 120),
    ("CPUAND", 60),
    ("CPUASL", 20),
    ("CPUBIT", 36),
    ("CPUBRA", 10),
    ("CPUCMP", 84),
    ("CPUDEC", 28),
    ("CPUEOR", 60),
    ("CPUINC", 28),
    ("CPUJMP", 8),
    ("CPULDR", 100),
    ("CPULSR", 20),
    ("CPUMOV", 8),
    ("CPUMSC", 6),
    ("CPUORA", 60),
    ("CPUPHL", 38),
    ("CPUPSR", 9),
    ("CPURET", 3),
    ("CPUROL", 20),
    ("CPUROR", 20),
    ("CPUSBC", 120),
    ("CPUSTR", 48),
    ("CPUTRN", 71),
    ("SPC700ADC", 26),
    ("SPC700AND", 28),
    ("SPC700DEC", 14),
    ("SPC700EOR", 26),
    ("SPC700INC", 14),
    ("SPC700ORA", 28),
    ("SPC700SBC", 26),
];

/// PeterLemon's tests show a page of tests at a time, clearing it before the next: the PASS
/// that the pages print add up. The screen is read after every instruction that moves the
/// VRAM address, as writes of the data port do, rather than at the end of each frame: a page
/// can come and go within a frame, as one does when the wait for vblank before it, polling
/// the NMI flag, reads $4210 as the flag is being set, which leaves it set for the next wait.
/// A failed test shows FAIL until the end.
#[test]
fn peterlemon_cputest() {
    let failed = ok_test::each(LEMON, |&(rom, passes)| {
        let mut snes = console(&format!("peterlemon/{rom}.sfc"))?;
        let (mut total, mut shown, mut text) = (0, 0, String::new());
        let mut vram_addr = snes.bus.ppu.vram_addr;
        while snes.bus.frame < 3000 {
            snes.step();
            if snes.bus.ppu.vram_addr == vram_addr {
                continue;
            }
            vram_addr = snes.bus.ppu.vram_addr;
            // The tilemap at word $7C00 (BG1SC $FC).
            text = screen(&snes, 0x7C00).join("\n");
            let now = text.matches("PAS").count();
            total += now.saturating_sub(shown);
            shown = now;
            if text.contains("FAIL") || total >= passes {
                break;
            }
        }
        let fails = text.contains("FAIL") || total != passes;
        if fails {
            eprintln!("{rom}: {total} PASS of {passes}:\n{text}");
        }
        fails.then_some(rom)
    });
    let failed: Vec<&str> = failed.into_iter().flatten().collect();
    assert!(failed.is_empty(), "{} fail: {}", failed.len(), failed.join(", "));
}

/// Overload's cx4test: seven checks of how the S-CPU sees the Cx4's RAM, ports and registers,
/// each showing PASS or FAIL on BG3, whose tilemap is at word $4000.
#[test]
fn cx4test() {
    let Some(mut snes) = console("cx4test/cx4test.sfc") else { return };
    let results = |t: &str| (t.matches("PASS").count(), t.matches("FAIL").count());
    let text = run(&mut snes, 0x4000, 300, |t| results(t).0 + results(t).1 == 7);
    assert_eq!(results(&text), (7, 0), "cx4test:\n{text}");
}
