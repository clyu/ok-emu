//! The programs that scripts/fetch-test-roms.sh fetches, against what they said and drew on a
//! console; without them the tests print "skipping" and pass.
//!
//! Those not named here have no result to compare that a program could judge: they measure times
//! that vary from run to run on a console too, are for the ear, or ask for buttons.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use okps_core::exe::Exe;
use okps_core::gpu::{HEIGHT, WIDTH};
use okps_core::memcard::MemoryCard;
use okps_core::pad::{PadInput, PadKind};
use okps_core::system::{PlayStation, Setup};

/// The START button.
const START: u32 = 8;

fn directory(name: &str) -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external").join(name);
    if !dir.is_dir() {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", dir.display());
        return None;
    }
    Some(dir)
}

fn console(path: &Path) -> PlayStation {
    let program = Exe::parse(&std::fs::read(path).unwrap()).unwrap();
    let setup = Setup {
        program: Some(Arc::new(program)),
        pads: [PadKind::Digital, PadKind::None],
        cards: [Some(MemoryCard::formatted()), None],
        ..Setup::default()
    };
    PlayStation::new(setup).unwrap()
}

/// What a program of ps1-tests printed after `frames` frames, and its console.
fn run(dir: &Path, name: &str, frames: u32) -> (String, PlayStation) {
    let file = Path::new(name).file_name().unwrap();
    let mut console = console(&dir.join(name).join(file).with_extension("exe"));
    for _ in 0..frames {
        console.run_frame();
        console.bus.spu.samples.clear();
    }
    (String::from_utf8_lossy(&console.bus.tty).into_owned(), console)
}

/// The pixels of an image that show 15-bit colours, with 5 bits for each colour.
fn image(path: &Path) -> Vec<[u8; 3]> {
    let mut decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).unwrap()));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().unwrap();
    let mut bytes = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut bytes).unwrap();
    assert_eq!((info.width as usize, info.height as usize), (WIDTH, HEIGHT));
    let samples = info.color_type.samples();
    // Those of a picture without colours have one sample.
    let last = samples.min(3) - 1;
    bytes.chunks_exact(samples).map(|p| [0, 1, 2].map(|i: usize| p[i.min(last)] >> 3)).collect()
}

/// Programs that judge themselves, with how many of their tests pass.
#[test]
fn programs_pass_their_own_tests() {
    let Some(dir) = directory("ps1-tests") else { return };
    let programs = [
        ("cpu/cop", 17, 60),
        ("cpu/code-in-io", 7, 60),
        ("gpu/gp0-e1", 10, 60),
        ("gpu/mask-bit", 5, 60),
        ("dma/dpcr", 2, 300),
        ("dma/otc-test", 15, 60),
        ("spu/memory-transfer", 9, 300),
        ("gte/test-all", 0, 300),
    ];
    let failed: Vec<String> = ok_test::each(&programs, |&(name, passes, frames)| {
        let (said, _) = run(&dir, name, frames);
        let passed = said.lines().filter(|l| l.trim_start().starts_with("pass")).count();
        let failed = said.lines().any(|l| l.trim_start().starts_with("fail"));
        let all = name != "gte/test-all" || said.contains("Passed tests: 1150") && said.contains("Failed tests: 0");
        (passed != passes || failed || !all).then(|| format!("{name}: {passed} of {passes} passed:\n{said}"))
    })
    .into_iter()
    .flatten()
    .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Programs that draw, with how many pixels of VRAM may differ from a console's: lines whose colours
/// the program did not set, and roundings of the MDEC.
#[test]
fn vram_is_as_on_a_console() {
    let Some(dir) = directory("ps1-tests") else { return };
    let programs = [
        ("gpu/clipping", 0),
        ("gpu/clut-cache", 0),
        ("gpu/quad", 0),
        ("gpu/rectangles", 0),
        ("gpu/texture-flip", 0),
        ("gpu/texture-overflow", 0),
        ("gpu/triangle", 0),
        ("gpu/uv-interpolation", 0),
        ("gpu/vram-to-vram-overlap", 0),
        ("gpu/lines", 64),
        ("mdec/4bit", 4),
        ("mdec/8bit", 4),
    ];
    let failed: Vec<String> = ok_test::each(&programs, |&(name, allowed)| {
        let (_, console) = run(&dir, name, 300);
        let expected = image(&dir.join(name).join("vram.png"));
        let colour = |v: u16| [v, v >> 5, v >> 10].map(|c| (c & 31) as u8);
        let drawn = console.bus.gpu.vram.iter().map(|&v| colour(v));
        let differ: Vec<usize> =
            drawn.zip(&expected).enumerate().filter(|(_, (a, b))| a != *b).map(|(i, _)| i).collect();
        let first = differ.first().map(|i| (i % WIDTH, i / WIDTH));
        (differ.len() > allowed).then(|| format!("{name}: {} pixels differ, the first at {first:?}", differ.len()))
    })
    .into_iter()
    .flatten()
    .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// amidog's tests show each result in green if it is right. The last does not come to its end here,
/// which takes it minutes, and the second spends most of its time in FlushCache.
#[test]
fn processor_tests_show_no_error() {
    let Some(dir) = directory("amidog") else { return };
    let programs = [("psxtest_cpu", 200, 1500), ("psxtest_cpx", 10_000, 120), ("psxtest_gte", 800, 500)];
    let failed: Vec<String> = ok_test::each(&programs, |&(name, frames, least)| {
        let mut console = console(&dir.join(name).with_extension("exe"));
        for frame in 0..frames {
            // Two of them have a menu first.
            let buttons = if (300..330).contains(&frame) { START } else { 0 };
            console.bus.controllers.pads[0].hold(PadInput { buttons, ..PadInput::default() });
            console.run_frame();
            console.bus.spu.samples.clear();
        }
        let (picture, size) = console.bus.gpu.picture();
        // A legend is below.
        let shown = picture.chunks(okps_core::gpu::STRIDE).take(200).flat_map(|line| &line[..size.width as usize]);
        let count = |colour: u16| shown.clone().filter(|&&v| v & 0x7FFF == colour).count();
        let (green, red, yellow) = (count(0x1F << 5), count(0x1F), count(0x1F << 5 | 0x1F));
        (green < least || red + yellow > 0)
            .then(|| format!("{name}: {green} pixels in green, {red} in red, {yellow} in yellow"))
    })
    .into_iter()
    .flatten()
    .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
