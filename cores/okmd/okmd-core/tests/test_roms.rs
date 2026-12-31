//! Test programs that show what fails on the screen, as text or in colours.
//! scripts/fetch-test-roms.sh fetches them; without them the tests print "skipping" and pass.

use std::path::Path;

use okmd_core::cart::Cartridge;
use okmd_core::io::{Pad, buttons};
use okmd_core::system::MegaDrive;
use okmd_core::vdp::render::STRIDE;

/// The colour green, as strong as it gets.
const GREEN: u16 = 7 << 3;

/// The console with a program, `None` if that is not there.
fn console(name: &str) -> Option<MegaDrive> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external/programs").join(name);
    let Ok(rom) = std::fs::read(&path) else {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", path.display());
        return None;
    };
    Some(MegaDrive::new(&Cartridge::parse(&rom).unwrap(), None, [Pad::SixButtons; 2]).unwrap())
}

/// The text on plane A of 64 columns, whose tiles are the characters from `first` on.
fn screen(md: &MegaDrive, first: u8) -> String {
    let vdp = &md.bus.vdp;
    let map = usize::from(vdp.regs[2] & 0x38) << 10;
    let ch = |at: usize| match vdp.vram[at + 1].wrapping_add(first) {
        c @ 0x20..0x7F => char::from(c),
        _ => ' ',
    };
    let row = |y: usize| (0..40).map(|x| ch(map + (y * 64 + x) * 2)).collect::<String>();
    (0..32).map(row).collect::<Vec<_>>().join("\n")
}

/// Presses a button, a little after the program has drawn its screen.
fn press(md: &mut MegaDrive, button: u16) {
    (0..10).for_each(|_| md.run_frame());
    md.bus.io.held[0] = button;
    (0..4).for_each(|_| md.run_frame());
    md.bus.io.held[0] = 0;
}

/// Runs frames until `done` says the text shows the end, up to `frames`; the last text.
fn run(md: &mut MegaDrive, first: u8, frames: u32, mut done: impl FnMut(&str) -> bool) -> String {
    let mut text = String::new();
    for _ in 0..frames {
        md.run_frame();
        text = screen(md, first);
        if done(&text) {
            break;
        }
    }
    text
}

/// VDPFIFOTesting by Nemesis: 56 tests of the VDP's ports, its FIFO and DMA, in pages.
#[test]
fn vdp_ports() {
    let Some(mut md) = console("vdpfifo.bin") else { return };
    for (page, total) in [9, 16, 19, 29, 34, 41, 50, 56].into_iter().enumerate() {
        // One test looks for each state that the FIFO can have 2,048 times, and misses one or finds
        // it, as its loop falls in step with the picture's lines or not: it may start in any frame.
        let before = md.save_state();
        let passed = (0..20).any(|delay| {
            md.load_state(&before).unwrap();
            (0..delay).for_each(|_| md.run_frame());
            if page > 0 {
                press(&mut md, buttons::START);
            }
            let all = format!("({total:3}/  0/{total:3})");
            let failed = format!("/{total:3})");
            run(&mut md, 0, 500, |text| text.contains(&failed)).contains(&all)
        });
        assert!(passed, "page {}:\n{}", page + 1, screen(&md, 0));
    }
}

/// Flamewing's test of ABCD, SBCD and NBCD with all operands, which counts wrong results.
#[test]
fn decimal_arithmetic() {
    let Some(mut md) = console("bcd.bin") else { return };
    let text = run(&mut md, 0, 1500, |text| text.matches("$00000 $00000").count() == 3);
    assert_eq!(text.matches("$00000 $00000").count(), 3, "{text}");
}

/// The colour of a dot of the last picture, with the lines above the usual ones.
fn dot(md: &MegaDrive, x: usize, y: usize) -> u16 {
    let (picture, width, _) = md.bus.vdp.renderer.picture();
    picture[y * width as usize + x]
}

/// realmonster's test of the lengths of all opcodes, which shows a green tile for each of two sums
/// that are right.
#[test]
fn opcode_lengths() {
    let Some(mut md) = console("opsizes.bin") else { return };
    (0..1300).for_each(|_| md.run_frame());
    assert_eq!([dot(&md, 220, 212), dot(&md, 252, 212)], [GREEN; 2]);
}

/// A program that runs all illegal opcodes, and shows green if each took its exception.
#[test]
fn illegal_opcodes() {
    let Some(mut md) = console("illegal.bin") else { return };
    (0..120).for_each(|_| md.run_frame());
    assert_eq!(dot(&md, 128, 120), GREEN);
}

/// Nemesis's test of the sprites' limits and masks, which shows its results with sprites that are
/// masked or not: pictures that had PASS or a tick at each of the nine tests, with 32 cells and 40.
#[test]
fn sprite_masks() {
    let Some(mut md) = console("spritemask.bin") else { return };
    let hash = |md: &MegaDrive| {
        let (picture, width, _) = md.bus.vdp.renderer.picture();
        let shown = picture.chunks(STRIDE).flat_map(|line| &line[..width as usize]);
        shown.fold(0xCBF2_9CE4_8422_2325u64, |h, &c| (h ^ u64::from(c)).wrapping_mul(0x100_0000_01B3))
    };
    (0..60).for_each(|_| md.run_frame());
    let narrow = hash(&md);
    // It asks for START, but does not drive the line that chooses it: at power-on that is C.
    press(&mut md, buttons::C);
    (0..60).for_each(|_| md.run_frame());
    assert_eq!((narrow, hash(&md)), (0x145D_551C_97EF_9105, 0xBC97_6FE0_D577_140E), "{}", screen(&md, 0));
}

/// The test of the 68000's speed from the SpritesMind forum
/// (<https://gendev.spritesmind.net/forum/viewtopic.php?t=3321>): how long each of 653
/// instructions takes in a loop, next to what a console takes. It shows those in red that differ
/// by more than what the refresh of ROM does to it. Only an address error is, which takes a
/// console 8 cycles more than the manual says; and accesses to RAM, whose refresh is not
/// emulated, to the Z80's bus and to the VDP come to about the same: they depend on what a loop
/// falls in step with.
#[test]
fn instruction_times() {
    let Some(mut md) = console("test_inst_speed.bin") else { return };
    let mut seen = 0;
    let mut wrong = Vec::new();
    while seen < 653 {
        // Each page's last row counts the instructions so far that were right, not and in all.
        let mut total = 0;
        let text = run(&mut md, b' ', 1000, |text| {
            total = text.split("RESULT:").nth(1).and_then(|row| row[8..11].parse().ok()).unwrap_or(0);
            total > seen
        });
        assert!(total > seen, "{text}");
        seen = total;
        for (y, row) in text.lines().enumerate().filter(|(_, row)| !row.contains("RESULT")) {
            // The measured time is in columns 32 to 34, in the colours of palette 1 if it is wrong.
            let palette = md.bus.vdp.vram[0xC000 + (y * 64 + 32) * 2] >> 5 & 3;
            let (Ok(measured), Ok(expected)) = (row[32..35].parse::<u32>(), row[36..39].parse::<u32>()) else {
                continue;
            };
            let about = row.contains(";A0=") || row.contains(";V") || row.contains(";CRAM");
            if palette == 1 && !(about && measured.abs_diff(expected) <= 1 + expected / 40) {
                wrong.push(format!("{} {measured} {expected}", row[..32].trim()));
            }
        }
        press(&mut md, buttons::START);
    }
    assert_eq!(wrong, ["MOVE.W 1(A0),D7 ;ADDRESS ERROR 54 62"]);
}
