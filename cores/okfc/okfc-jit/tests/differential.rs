//! Differential tests: the JIT must be indistinguishable from the interpreter.
//!
//! Two consoles run the same program, one interpreted and one with the JIT; after every frame
//! their complete save states (CPU, RAM, PPU, APU, mapper, scheduler) and frame buffers must be
//! identical.

use std::path::{Path, PathBuf};

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::input::buttons;
use okfc_core::mapper::barcode::{MARGIN_MODULES, MODULE_CYCLES};
use okfc_jit::{Jit, JitConfig, lockstep};
use proptest::prelude::*;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");

/// The JIT with the most code run compiled: as games run it, but that it compiles code the first
/// time it runs; and with blocks that do not jump to each other either, which comparing the
/// consoles after each needs ([`lockstep`](okfc_jit::lockstep)).
const CHAINED: JitConfig = JitConfig { chaining: true, eager: true, cache_size: 32 << 20 };
const UNCHAINED: JitConfig = JitConfig { chaining: false, ..CHAINED };

/// Run both engines for `frames` frames; `input(frame)` gives controller-1 buttons.
fn lockstep(cart: &Cartridge, frames: u64, input: impl Fn(u64) -> u8, what: &str) -> okfc_jit::JitStats {
    lockstep_with(CHAINED, cart, frames, input, what)
}

fn lockstep_with(
    config: JitConfig,
    cart: &Cartridge,
    frames: u64,
    input: impl Fn(u64) -> u8,
    what: &str,
) -> okfc_jit::JitStats {
    lockstep_doing(config, cart, frames, input, |_, _| (), what)
}

/// [`lockstep_with`], with `before(frame, console)` done to the consoles before each frame,
/// such as swiping a barcode. A third runs the JIT as games do, which interprets new code once: the
/// counters are those of the one with `config`.
fn lockstep_doing(
    config: JitConfig,
    cart: &Cartridge,
    frames: u64,
    input: impl Fn(u64) -> u8,
    before: impl Fn(u64, &mut Nes),
    what: &str,
) -> okfc_jit::JitStats {
    let mut reference = Nes::new(cart).unwrap();
    let mut jitted =
        [config, JitConfig { eager: false, ..config }].map(|c| (c, Nes::new(cart).unwrap(), Jit::new(c).unwrap()));
    let dots = reference.bus.ppu.dot_clock();
    for frame in 0..frames {
        reference.set_buttons(0, input(frame));
        before(frame, &mut reference);
        reference.run_frame();
        let state = reference.save_state();
        for (config, nes, jit) in &mut jitted {
            nes.set_buttons(0, input(frame));
            before(frame, nes);
            jit.run_frame(nes);
            if state != nes.save_state() || reference.frame_buffer() != nes.frame_buffer() {
                let detail = find_divergence(*config, cart, frame + 1, &input, &before);
                panic!("{what}: diverged in frame {frame}, with {config:?}\n{detail}");
            }
        }
    }
    let [(_, nes, jit), (_, played, _)] = &jitted;
    // `ok-emu bench` reports the dots of each path as shares of the whole.
    if okfc_core::counters::ENABLED {
        for console in [&reference, nes, played] {
            let p = console.counters().ppu;
            let counted = p.line_dots + p.span_dots + p.idle_dots + p.ticked_dots;
            assert_eq!(counted, console.bus.ppu.dot_clock() - dots, "{what}: PPU dots counted by path: {p:?}");
        }
    }
    jit.stats()
}

/// Re-run without chaining and compare after every dispatcher slice to locate the first
/// diverging instruction.
fn find_divergence(
    config: JitConfig,
    cart: &Cartridge,
    frames: u64,
    input: &impl Fn(u64) -> u8,
    before: &impl Fn(u64, &mut Nes),
) -> String {
    let mut reference = Nes::new(cart).unwrap();
    let mut nes = Nes::new(cart).unwrap();
    let mut jit = Jit::new(JitConfig { chaining: false, ..config }).unwrap();
    for frame in 0..frames {
        reference.set_buttons(0, input(frame));
        nes.set_buttons(0, input(frame));
        before(frame, &mut reference);
        before(frame, &mut nes);
        if let Err(detail) = lockstep::run_frame_compared(&mut reference, &mut nes, &mut jit) {
            return detail;
        }
    }
    lockstep::NOT_FOUND.to_string()
}

/// nestest.nes from the third-party test ROM set, or `None` (with a note) if it is missing.
fn nestest_cart() -> Option<Cartridge> {
    let path = format!("{ROOT}/tests/roms/external/visual/other/nestest.nes");
    if !Path::new(&path).exists() {
        eprintln!("skipping: {path} not found (run scripts/fetch-test-roms.sh)");
        return None;
    }
    Some(Cartridge::load(&path).unwrap())
}

#[test]
fn nestest_interactive() {
    if !Jit::supported() {
        return;
    }
    let Some(cart) = nestest_cart() else { return };
    // Run the official tests, switch to the unofficial page, run those too.
    let input = |f: u64| match f {
        60..=64 => buttons::START,
        200..=204 => buttons::SELECT,
        240..=244 => buttons::START,
        _ => 0,
    };
    let s = lockstep(&cart, 400, input, "nestest");
    eprintln!("{s:?}");
}

#[test]
fn tiny_code_cache_flushes_and_stays_exact() {
    if !Jit::supported() {
        return;
    }
    let Some(cart) = nestest_cart() else { return };
    let input = |f: u64| match f {
        60..=64 => buttons::START,
        200..=204 => buttons::SELECT,
        240..=244 => buttons::START,
        _ => 0,
    };
    let config = JitConfig { cache_size: 64 * 1024, ..CHAINED };
    let s = lockstep_with(config, &cart, 400, input, "nestest with a 64 KiB cache");
    assert!(s.flushes > 0, "the cache should have overflowed: {s:?}");
}

fn external_roms() -> Vec<PathBuf> {
    let dir = PathBuf::from(format!("{ROOT}/tests/roms/external"));
    let mut out = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("nes")) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn test_roms_match_interpreter() {
    if !Jit::supported() {
        return;
    }
    let roms = external_roms();
    if roms.is_empty() {
        eprintln!("skipping: run scripts/fetch-test-roms.sh to enable");
        return;
    }
    let stats = ok_test::each(&roms, |path| {
        let cart = Cartridge::load(path).unwrap();
        let name = path.strip_prefix(Path::new(ROOT)).unwrap_or(path).display().to_string();
        lockstep(&cart, 300, |_| 0, &name)
    });
    let mut total = okfc_jit::JitStats::default();
    for s in stats {
        total.compiled_insns += s.compiled_insns;
        total.interpreted += s.interpreted;
        total.fastmem_faults += s.fastmem_faults;
        total.self_modified += s.self_modified;
        total.blocks_compiled += s.blocks_compiled;
    }
    eprintln!("{} ROMs; {total:?}", roms.len());
}

/// A 32 KiB NROM image whose PRG is `prg` (reset vector included).
fn cart_from_prg(prg: &[u8]) -> Cartridge {
    let mut img = b"NES\x1A\x02\x01\x00\x00".to_vec();
    img.resize(16, 0);
    img.extend_from_slice(prg);
    // CHR: a simple pattern so rendering produces something.
    img.extend((0..0x2000u32).map(|i| (i * 7 + (i >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 UxROM (mapper 2) image with 8 KiB CHR-RAM.
fn uxrom_cart(prg: &[u8], submapper: u8) -> Cartridge {
    let banks = (prg.len() / 0x4000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, banks, 0, 0x21, 0x08, submapper << 4, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 180 (UxROM with the first bank fixed) image with 8 KiB CHR-RAM. The board
/// always has bus conflicts.
fn uxrom180_cart(prg: &[u8]) -> Cartridge {
    let banks = (prg.len() / 0x4000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, banks, 0, 0x41, 0xB8, 0, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 94 (UN1ROM: UxROM with the bank number in bits 2-4) image with 8 KiB
/// CHR-RAM. The board always has bus conflicts.
fn un1rom_cart(prg: &[u8]) -> Cartridge {
    let banks = (prg.len() / 0x4000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, banks, 0, 0xE1, 0x58, 0, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 image of the Sunsoft-2: mapper 93 (the Sunsoft-3R board) with 8 KiB CHR-RAM, or
/// mapper 89 (the Sunsoft-3 board) with 128 KiB of patterned CHR-ROM, like the games.
fn sunsoft2_cart(prg: &[u8], mapper: u8) -> Cartridge {
    let banks = (prg.len() / 0x4000) as u8;
    let (chr_banks, flags6, chr_ram) = if mapper == 89 { (16, 0x90, 0) } else { (0, 0xD1, 0x07) };
    let mut img = vec![b'N', b'E', b'S', 0x1A, banks, chr_banks, flags6, 0x58, 0, 0, 0, chr_ram, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    if mapper == 89 {
        img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 13) as u8));
    }
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 AxROM (mapper 7) image with 8 KiB CHR-RAM.
fn axrom_cart(prg: &[u8], submapper: u8) -> Cartridge {
    let units = (prg.len() / 0x4000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, units, 0, 0x70, 0x08, submapper << 4, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 34 BNROM (submapper 2) image with 8 KiB CHR-RAM.
fn bnrom_cart(prg: &[u8]) -> Cartridge {
    let units = (prg.len() / 0x4000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, units, 0, 0x20, 0x28, 0x20, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 34 NINA-001 (submapper 1) image with 8 KiB of PRG-RAM, whose last 2 KiB hold
/// the registers, and 64 KiB of patterned CHR-ROM (sixteen 4 KiB banks).
fn nina_cart(prg: &[u8]) -> Cartridge {
    let units = (prg.len() / 0x4000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, units, 8, 0x21, 0x28, 0x10, 0, 0x07, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x10000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 12) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 CNROM (mapper 3) image with 32 KiB of patterned CHR-ROM (four 8 KiB banks).
fn cnrom_cart(prg: &[u8], submapper: u8) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0x31, 0x08, submapper << 4, 0, 0, 0];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 13) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 13 (CPROM) image with the board's 16 KiB of CHR-RAM, vertical mirroring.
fn cprom_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 0, 0xD1, 0x08, 0, 0, 0, 0x08];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 185 image (CNROM whose latch bits 0-1 are the CHR-ROM's chip selects)
/// with 8 KiB of patterned CHR-ROM.
fn cnrom185_cart(prg: &[u8], submapper: u8) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 1, 0x91, 0xB8, submapper << 4, 0, 0, 0];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x2000u32).map(|i| (i * 7 + (i >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 GxROM (mapper 66) image with 32 KiB of patterned CHR-ROM (four 8 KiB banks).
fn gxrom_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0x21, 0x48, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 13) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 140 (Jaleco JF-11/JF-14) image with 128 KiB of patterned CHR-ROM (sixteen
/// 8 KiB banks), the latch at $6000-$7FFF and no PRG-RAM.
fn jaleco140_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, 0xC1, 0x88, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 13) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 86 (Jaleco JF-13) image with 64 KiB of patterned CHR-ROM (eight 8 KiB
/// banks), the bank register at $6000-$6FFF, the speech chip at $7000-$7FFF and no PRG-RAM.
fn jaleco86_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 8, 0x61, 0x58, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x10000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 13) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 87 (J87) image with 32 KiB of patterned CHR-ROM (four 8 KiB banks), the
/// latch at $6000-$7FFF and no PRG-RAM.
fn j87_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0x71, 0x58, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 13) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 184 (Sunsoft-1) image with 32 KiB of patterned CHR-ROM (eight 4 KiB banks),
/// the latch at $6000-$7FFF and no PRG-RAM.
fn sunsoft1_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0x81, 0xB8, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 12) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// An iNES MMC3 (mapper 4) image with 8 KiB PRG-RAM and 32 KiB of patterned CHR-ROM.
fn mmc3_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// [`mmc3_cart`] as a TxSROM board (mapper 118), whose CHR banks select the nametables.
fn txsrom_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0x60, 0x70, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// [`mmc3_cart`] as a TQROM board (mapper 119), whose CHR banks with bit 6 set select its
/// 8 KiB of CHR-RAM instead.
fn tqrom_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0x70, 0x70, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// [`mmc3_cart`] with Acclaim's MC-ACC: NES 2.0 mapper 4, submapper 3, 8 KiB PRG-RAM.
fn mc_acc_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0x40, 0x08, 0x30, 0, 0x07, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// [`mmc3_cart`] as an MMC6: NES 2.0 mapper 4, submapper 1, with the battery and 1 KiB of
/// PRG-NVRAM, the RAM inside the chip.
fn mmc6_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0x42, 0x08, 0x10, 0, 0x40, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 NES-QJ (mapper 47) image like Super Spike V'Ball + Nintendo World Cup: 256 KiB of
/// PRG-ROM and of patterned CHR-ROM, whose two blocks of 128 KiB differ, and no PRG-RAM.
fn qj_cart(prg: &[u8]) -> Cartridge {
    multicart(47, prg)
}

/// A NES 2.0 PAL-ZZ (mapper 37) image like Super Mario Bros. + Tetris + Nintendo World Cup, of
/// the same ROMs as [`qj_cart`].
fn zz_cart(prg: &[u8]) -> Cartridge {
    multicart(37, prg)
}

/// [`qj_cart`] for `mapper`.
fn multicart(mapper: u8, prg: &[u8]) -> Cartridge {
    assert_eq!(prg.len(), 0x40000);
    let mut img = vec![b'N', b'E', b'S', 0x1A, 16, 32, mapper << 4, mapper & 0xF0 | 0x08, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x40000u32).map(|i| (i * 7 + (i >> 4) + (i >> 17) * 0x55) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// An iNES MMC5 (mapper 5) image (so 64 KiB of PRG-RAM) with 128 KiB of patterned CHR-ROM.
fn mmc5_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, 0x50, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A Bandai FCG (mapper 16) image with 32 KiB of patterned CHR-ROM: NES 2.0 with `submapper`
/// (4 FCG-1/2, 5 LZ93D50 with a 24C02), or iNES 1.0 for 0 (registers in both ranges and the
/// EEPROM); with `mapper` 159, NES 2.0 with the LZ93D50 and an X24C01.
fn bandai_cart(prg: &[u8], mapper: u8, submapper: u8) -> Cartridge {
    let (flags7, nvram) = match (mapper, submapper) {
        (159, _) => (0x98, 0x10),
        (_, 0) => (0x10, 0),
        (_, 5) => (0x18, 0x20),
        _ => (0x18, 0),
    };
    let flags6 = mapper << 4 | 0x02;
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, flags6, flags7, submapper << 4, 0, nvram];
    img.resize(16, 0);
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 153 image (the LZ93D50 with 8 KiB of battery-backed WRAM) of 512 KiB of
/// PRG-ROM, with 8 KiB of CHR-RAM.
fn bandai153_cart(prg: &[u8]) -> Cartridge {
    assert_eq!(prg.len(), 0x80000);
    let mut img = vec![b'N', b'E', b'S', 0x1A, 32, 0, 0x92, 0x98, 0, 0, 0x70, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 157 image (the Datach) with the cartridge's X24C01 and 8 KiB of CHR-RAM.
fn datach_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 0, 0xD2, 0x98, 0, 0, 0x10, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// Frames of white card that a swipe takes to bring its bars to the reader.
const CARD_LEAD_FRAMES: u64 = MARGIN_MODULES as u64 * MODULE_CYCLES / 29_781 + 1;
/// The frame of the second swipe: five frames into the bars of the first, which last longer.
const SECOND_SWIPE: u64 = 1 + CARD_LEAD_FRAMES + 5;
/// Frames that run the bars of the second card, the shorter one, to their end.
const CARD_FRAMES: u64 = SECOND_SWIPE + CARD_LEAD_FRAMES + 8;

/// Swipe a card past the Datach's barcode reader before frame 1, and another before frame
/// [`SECOND_SWIPE`], while the previous one is still passing.
fn swipe_cards(frame: u64, nes: &mut Nes) {
    let code = match frame {
        1 => "4006381333931",
        SECOND_SWIPE => "7351353",
        _ => return,
    };
    nes.swipe_barcode(code).unwrap();
}

/// A Namco 163 (mapper 19) image with 64 KiB of patterned CHR-ROM and battery-backed 8 KiB
/// PRG-RAM: NES 2.0 with `submapper` (2 without expansion sound, 5 loud), or iNES 1.0 for 0.
fn namco163_cart(prg: &[u8], submapper: u8) -> Cartridge {
    let (flags7, nvram) = if submapper == 0 { (0x10, 0) } else { (0x18, 0x70) };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 8, 0x32, flags7, submapper << 4, 0, nvram];
    img.resize(16, 0);
    img.extend_from_slice(prg);
    img.extend((0..0x10000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 VRC2 or VRC4 image (mapper 21, 22, 23 or 25, and its submapper) with 64 KiB of
/// patterned CHR-ROM; `ram` is header byte 10 (PRG-RAM and PRG-NVRAM sizes).
fn vrc4_cart(prg: &[u8], mapper: u8, submapper: u8, ram: u8) -> Cartridge {
    let (flags6, flags7) = ((mapper & 0x0F) << 4 | u8::from(ram >= 0x10) << 1, mapper & 0xF0 | 0x08);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 8, flags6, flags7, submapper << 4, 0, ram];
    img.resize(16, 0);
    img.extend_from_slice(prg);
    img.extend((0..0x10000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// Where a VRC2 or VRC4 board has the chip's register `addr` ($x000-$x003): the CPU address
/// lines that drive the chip's A0 and A1 (the lower ones without a submapper).
fn vrc4_reg(mapper: u8, submapper: u8, addr: u16) -> [u8; 2] {
    let higher = submapper == 2 || submapper == 4;
    let (a0, a1) = match (mapper, higher) {
        (21, false) => (1, 2),
        (21, true) => (6, 7),
        (23, false) => (0, 1),
        (23, true) => (2, 3),
        (22 | 25, false) => (1, 0),
        _ => (3, 2),
    };
    (addr & 0xF000 | (addr & 1) << a0 | (addr >> 1 & 1) << a1).to_le_bytes()
}

/// A NES 2.0 VRC6 image (mapper 24, or 26 with A0 and A1 swapped) with 64 KiB of patterned
/// CHR-ROM and battery-backed 8 KiB PRG-RAM.
fn vrc6_cart(prg: &[u8], mapper: u8) -> Cartridge {
    let (flags6, flags7) = ((mapper & 0x0F) << 4 | 0x02, mapper & 0xF0 | 0x08);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 8, flags6, flags7, 0, 0, 0x70];
    img.resize(16, 0);
    img.extend_from_slice(prg);
    img.extend((0..0x10000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 VRC7 image (mapper 85; submapper 1 takes A3 for the second register of a pair,
/// 2 takes A4) with 8 KiB of CHR-RAM and battery-backed 8 KiB PRG-RAM, like Lagrange Point.
fn vrc7_cart(prg: &[u8], submapper: u8) -> Cartridge {
    let mut img =
        vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 0, 0x52, 0x58, submapper << 4, 0, 0x70, 0x07];
    img.resize(16, 0);
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 MMC2 (mapper 9) or MMC4 (10) image with 128 KiB of patterned CHR-ROM; the MMC4
/// has battery-backed 8 KiB PRG-RAM, like Fire Emblem.
fn mmc2_cart(prg: &[u8], mapper: u8) -> Cartridge {
    let (flags6, prg_ram) = if mapper == 10 { (0xA2, 0x70) } else { (0x90, 0) };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, flags6, 0x08, 0, 0, prg_ram, 0];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 12) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Konami VRC3 (mapper 73) image with 8 KiB of CHR-RAM, vertical mirroring, and
/// 8 KiB of PRG-RAM (like Salamander) if `ram`.
fn vrc3_cart(prg: &[u8], ram: bool) -> Cartridge {
    let banks = (prg.len() / 0x4000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, banks, 0, 0x91, 0x48, 0, 0, if ram { 0x07 } else { 0 }, 0x07];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Konami VRC1 (mapper 75) image with 128 KiB of patterned CHR-ROM, like King Kong
/// 2, or a four-screen one, like the Vs. System boards.
fn vrc1_cart(prg: &[u8], four_screen: bool) -> Cartridge {
    let flags6 = 0xB0 | if four_screen { 0x08 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, flags6, 0x48, 0, 0, 0, 0];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 12) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Sunsoft FME-7 (mapper 69) image with 64 KiB of patterned CHR-ROM, and
/// battery-backed 8 KiB PRG-RAM (like Honoo no Toukyuuji - Dodge Danpei 2) if `ram`.
fn fme7_cart(prg: &[u8], ram: bool) -> Cartridge {
    let flags6 = 0x50 | u8::from(ram) << 1;
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 8, flags6, 0x48, 0, 0];
    img.extend_from_slice(&[if ram { 0x70 } else { 0 }, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x10000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Irem H3001 (mapper 65) image with 128 KiB of patterned CHR-ROM, like Spartan X
/// 2, and battery-backed 8 KiB PRG-RAM, which no game has, if `ram`.
fn h3001_cart(prg: &[u8], ram: bool) -> Cartridge {
    let flags6 = 0x10 | u8::from(ram) << 1;
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, flags6, 0x48, 0, 0];
    img.extend_from_slice(&[if ram { 0x70 } else { 0 }, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Sunsoft-3 (mapper 67) image with 128 KiB of patterned CHR-ROM, like the games,
/// and battery-backed 8 KiB PRG-RAM, which no game has, if `ram`.
fn sunsoft3_cart(prg: &[u8], ram: bool) -> Cartridge {
    let flags6 = 0x30 | u8::from(ram) << 1;
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, flags6, 0x48, 0, 0];
    img.extend_from_slice(&[if ram { 0x70 } else { 0 }, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 11) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Irem G-101 (mapper 32) image with 128 KiB of patterned CHR-ROM, like the games,
/// on Major League's board (one screen, no $9000) for submapper 1, and with 8 KiB of PRG-RAM
/// like Image Fight if `ram`.
fn g101_cart(prg: &[u8], submapper: u8, ram: bool) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, 0x00, 0x28, submapper << 4, 0];
    img.extend_from_slice(&[if ram { 0x07 } else { 0 }, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Taito X1-005 image, mapper 80 or 207 (Fudou Myouou Den's board, whose CHR banks
/// select the nametables), with 128 KiB of patterned CHR-ROM and the chip's 128 bytes of RAM,
/// battery-backed if `battery`, like the games.
fn x1005_cart(prg: &[u8], mapper: u8, battery: bool) -> Cartridge {
    let flags6 = (mapper & 0x0F) << 4 | u8::from(battery) << 1;
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, flags6, mapper & 0xF0 | 0x08, 0, 0];
    img.extend_from_slice(&[if battery { 0x10 } else { 0x01 }, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Taito X1-017 image, mapper 82 or 552, with 128 KiB of patterned CHR-ROM and the
/// chip's RAM, battery-backed like the games' (8 KiB of PRG-NVRAM in the header).
fn x1017_cart(prg: &[u8], mapper: u16) -> Cartridge {
    let [lo, hi] = mapper.to_le_bytes();
    let (flags6, flags7) = ((lo & 0x0F) << 4 | 0x02, lo & 0xF0 | 0x08);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, flags6, flags7, hi, 0];
    img.extend_from_slice(&[0x70, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// The 8 KiB banks of a mapper 82 image of 128 KiB in the ROM's order, which mapper 552 gives:
/// bank `b` of the image is the ROM's bank with the four bits of `b` reversed. Both images
/// then run alike.
fn x1017_rom_order(prg: &[u8]) -> Vec<u8> {
    let mut rom = vec![0; prg.len()];
    for (b, bank) in prg.chunks(0x2000).enumerate() {
        let to = usize::from((b as u8).reverse_bits() >> 4);
        rom[to * 0x2000..][..0x2000].copy_from_slice(bank);
    }
    rom
}

/// A NES 2.0 Bandai 74161/32 image, mapper 70 with vertical mirroring or mapper 152 (one
/// screen, switched by the latch), with 128 KiB of patterned CHR-ROM.
fn bandai74161_cart(prg: &[u8], mapper: u8) -> Cartridge {
    let flags6 = (mapper & 0x0F) << 4 | u8::from(mapper == 70);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, flags6, mapper & 0xF0 | 0x08, 0, 0];
    img.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 13) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Jaleco JF-17 (mapper 72) or JF-19 (mapper 92) image with vertical mirroring and
/// 128 KiB of patterned CHR-ROM, like the games.
fn jf17_cart(prg: &[u8], mapper: u8) -> Cartridge {
    let (flags6, flags7) = (mapper << 4 | 0x01, mapper & 0xF0 | 0x08);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, flags6, flags7, 0, 0];
    img.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 13) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Irem LROG017 (mapper 77) image with 32 KiB of patterned CHR-ROM (sixteen 2 KiB
/// banks), four-screen nametables and 8 KiB of CHR-RAM, like Napoleon Senki's.
fn lrog017_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 4, 0xD8, 0x48, 0, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x8000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 11) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Jaleco SS88006 (mapper 18) image with 128 KiB of patterned CHR-ROM, like the
/// games, and battery-backed 8 KiB PRG-RAM if `ram`, like Jajamaru Gekimaden.
fn ss88006_cart(prg: &[u8], ram: bool) -> Cartridge {
    let flags6 = 0x20 | u8::from(ram) << 1;
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, flags6, 0x18, 0, 0];
    img.extend_from_slice(&[if ram { 0x70 } else { 0 }, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 78 image of the given submapper (3: Holy Diver's horizontal or vertical
/// mirroring, 1: Cosmo Carrier's single screen) with 128 KiB of patterned CHR-ROM.
fn irem74161_cart(prg: &[u8], submapper: u8) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 16, 0xE0, 0x48, submapper << 4, 0];
    img.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x20000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 13) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 97 (Irem TAM-S1) image with 8 KiB of patterned CHR-ROM, so that the
/// mirroring switches show (the game has 8 KiB of CHR-RAM; the board does not bank CHR).
fn tam_s1_cart(prg: &[u8]) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 1, 0x10, 0x68, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend((0..0x2000u32).map(|i| (i * 7 + (i >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 33 (TC0190) or 48 (TC0690) image with 256 KiB of patterned CHR-ROM.
fn tc0190_cart(prg: &[u8], mapper: u8) -> Cartridge {
    let (flags6, flags7) = ((mapper & 0x0F) << 4, mapper & 0xF0 | 0x08);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 32, flags6, flags7, 0, 0];
    img.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x40000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Sunsoft-4 (mapper 68) image with 256 KiB of patterned CHR-ROM and 8 KiB of
/// PRG-RAM; on submapper 1, `prg` is 128 KiB of internal ROM followed by the option ROM.
fn sunsoft4_cart(prg: &[u8], submapper: u8) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 32, 0x40, 0x48, submapper << 4, 0];
    img.extend_from_slice(&[0x07, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..0x40000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 Namco 108 image: mapper 206 with 64 KiB of patterned CHR-ROM, mapper 95 with
/// 32 KiB, or mapper 88, 154 or 76 with 128 KiB; vertical mirroring (which mapper 154 replaces
/// with its one-screen page, and mapper 95 with the pages its CHR banks select).
fn namco108_cart(prg: &[u8], mapper: u8) -> Cartridge {
    let chr_units: u8 = match mapper {
        206 => 8,
        95 => 4,
        _ => 16,
    };
    let (flags6, flags7) = ((mapper & 0x0F) << 4 | 0x01, mapper & 0xF0 | 0x08);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_units, flags6, flags7, 0, 0];
    img.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..u32::from(chr_units) * 0x2000).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 mapper 210 image with 256 KiB of patterned CHR-ROM: the Namco 340 (submapper 2),
/// or the Namco 175 (submapper 1) wired for vertical mirroring, with 8 KiB of PRG-RAM.
fn namco175_cart(prg: &[u8], submapper: u8) -> Cartridge {
    let ram = if submapper == 1 { 0x07 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, 32, 0x21, 0xD8, submapper << 4, 0, ram];
    img.resize(16, 0);
    img.extend_from_slice(prg);
    img.extend((0..0x40000u32).map(|i| (i * 7 + (i >> 4)) as u8 ^ (i >> 10) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 MMC1 image: SKROM-like (8 KiB PRG-RAM, 32 KiB of patterned CHR-ROM) or
/// SOROM-like (16 KiB of banked PRG-RAM, 8 KiB CHR-RAM); mapper 155 (MMC1A, whose PRG-RAM
/// $E000 bit 4 leaves enabled) with `mmc1a`, otherwise mapper 1.
fn mmc1_cart(prg: &[u8], sorom: bool, mmc1a: bool) -> Cartridge {
    let (chr, prg_ram, chr_ram) = if sorom { (0, 0x08, 0x07) } else { (4, 0x07, 0) };
    let (b6, b7) = if mmc1a { (0xB0, 0x98) } else { (0x10, 0x08) };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr, b6, b7, 0, 0, prg_ram, chr_ram];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..usize::from(chr) * 0x2000).map(|i| (i as u32 * 7 + (i as u32 >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

/// A NES 2.0 NES-EVENT (mapper 105) image like the Nintendo World Championships cartridge:
/// 256 KiB of PRG-ROM in two chips, 8 KiB of PRG-RAM and 8 KiB of CHR-RAM.
fn nes_event_cart(prg: &[u8]) -> Cartridge {
    assert_eq!(prg.len(), 0x40000);
    let mut img = vec![b'N', b'E', b'S', 0x1A, 16, 0, 0x90, 0x68, 0, 0, 0x07, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// A subroutine that loads A into the MMC1 register at `addr` through the serial port.
fn mmc1_serial_routine(addr: u16) -> Vec<u8> {
    let [lo, hi] = addr.to_le_bytes();
    let mut code = Vec::new();
    for i in 0..5 {
        code.extend_from_slice(&[0x8D, lo, hi]); // STA addr
        code.push(if i < 4 { 0x4A } else { 0x60 }); // LSR A, then RTS
    }
    code
}

/// Bank switching in awkward places on UxROM ([`switches_under_running_code_16k`]).
#[test]
fn uxrom_bank_switching_matches_interpreter() {
    switches_under_running_code_16k(|prg| uxrom_cart(prg, 2), Fixed16k::LastHigh, 0, "UxROM bank switching");
}

/// Mapper 94 takes the bank number from bits 2-4 ([`switches_under_running_code_16k`]).
#[test]
fn un1rom_bank_switching_matches_interpreter() {
    switches_under_running_code_16k(un1rom_cart, Fixed16k::LastHigh, 2, "mapper 94 bank switching");
}

/// Mapper 180 switches the bank at $C000, which holds the vectors
/// ([`switches_under_running_code_16k`]).
#[test]
fn uxrom180_bank_switching_matches_interpreter() {
    switches_under_running_code_16k(uxrom180_cart, Fixed16k::FirstLow, 0, "mapper 180 bank switching");
}

/// Mapper 97 switches the bank at $C000, which holds the vectors, through its register at
/// $8000-$BFFF in the fixed bank ([`switches_under_running_code_16k`]).
#[test]
fn tam_s1_bank_switching_matches_interpreter() {
    switches_under_running_code_16k(tam_s1_cart, Fixed16k::LastLow, 0, "mapper 97 bank switching");
}

/// Which 16 KiB bank a board with a switchable and a fixed one fixes, and where.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fixed16k {
    /// The last bank at $C000 (UxROM).
    LastHigh,
    /// The first bank at $8000 (mapper 180).
    FirstLow,
    /// The last bank at $8000 (mapper 97).
    LastLow,
}

/// Bank switching in awkward places on a board with a switchable and a fixed 16 KiB bank: a
/// routine in the switchable bank replaces its own bank through a fastmem store
/// (`STA ($F0),Y`), and the NMI handler switches banks under whatever code it interrupted. Four
/// banks, selected through a table in the fixed bank whose entry `n` holds the value that
/// selects bank `n` (`n << shift`), as bus conflicts need (on for UxROM and mappers 94 and 180;
/// mapper 97 has none). A fixed bank at $8000 leaves the vectors in the switchable bank: every
/// bank ends with them.
fn switches_under_running_code_16k(cart: fn(&[u8]) -> Cartridge, layout: Fixed16k, shift: u32, what: &str) {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 4;
    let (fixed_bank, fixed, window) = match layout {
        Fixed16k::LastHigh => (BANKS - 1, 0xC000u16, 0x8000u16),
        Fixed16k::FirstLow => (0, 0x8000, 0xC000),
        Fixed16k::LastLow => (BANKS - 1, 0x8000, 0xC000),
    };
    let mut prg = vec![0xEA; BANKS * 0x4000];
    for b in 0..BANKS {
        let next = ((b + 1) % BANKS) as u8;
        #[rustfmt::skip]
        let routine = [
            b as u8,              // 00 bank marker
            0xA9, 0x40 + b as u8, // 01 LDA #$40+b
            0x9D, 0x10, 0x03,     // 03 STA $0310,X
            0xA0, next,           // 06 LDY #next
            0xB1, 0xF0,           // 08 LDA ($F0),Y
            0x91, 0xF0,           // 0A STA ($F0),Y     ; switch our own bank
            0xEE, 0x20, 0x03,     // 0C INC $0320 (fetched from the new bank)
            0x60,                 // 0F RTS
        ];
        prg[b * 0x4000..][..routine.len()].copy_from_slice(&routine);
    }
    let start = fixed + 0x2000;
    let [table_lo, table_hi] = (fixed + 0x3F00).to_le_bytes();
    let [routine_lo, routine_hi] = (window + 1).to_le_bytes();
    let [loop_lo, loop_hi] = (start + 0x0F).to_le_bytes();
    let [two_lo, two_hi] = (fixed + 0x3F02).to_le_bytes();
    let two = 2u8 << shift;
    #[rustfmt::skip]
    let main = [
        0xA9, table_lo, 0x85, 0xF0,       // 00 LDA #<table / STA $F0
        0xA9, table_hi, 0x85, 0xF1,       // 04 LDA #>table / STA $F1   ; ($F0) -> bank table
        0xA9, 0x80, 0x8D, 0x00, 0x20,     // 08 LDA #$80 / STA $2000    ; NMI on
        0xA2, 0x00,                       // 0D LDX #$00
        0x8A,                             // 0F TXA
        0x29, 0x03,                       // 10 AND #$03
        0xA8,                             // 12 TAY
        0xB1, 0xF0,                       // 13 LDA ($F0),Y
        0x91, 0xF0,                       // 15 STA ($F0),Y             ; select bank Y
        0x20, routine_lo, routine_hi,     // 17 JSR window+1
        0xE8,                             // 1A INX
        0x4C, loop_lo, loop_hi,           // 1B JMP $0F
        0x48,                             // 1E NMI: PHA
        0xEE, 0x00, 0x04,                 // 1F INC $0400
        0xA9, two, 0x8D, two_lo, two_hi,  // 22 LDA #two / STA table+2 ; switch to bank 2
        0x68,                             // 27 PLA
        0x40,                             // 28 RTI
    ];
    let fixed = fixed_bank * 0x4000;
    prg[fixed + 0x2000..][..main.len()].copy_from_slice(&main);
    for n in 0..=255u8 {
        prg[fixed + 0x3F00 + usize::from(n)] = n << shift;
    }
    let [nmi_lo, nmi_hi] = (start + 0x1E).to_le_bytes();
    let [reset_lo, reset_hi] = start.to_le_bytes();
    let [irq_lo, irq_hi] = (start + 0x28).to_le_bytes();
    for bank in prg.chunks_mut(0x4000) {
        bank[0x3FFA..].copy_from_slice(&[nmi_lo, nmi_hi, reset_lo, reset_hi, irq_lo, irq_hi]);
    }
    let s = lockstep(&cart(&prg), 120, |_| 0, what);
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
}

/// Two banks with different code at the same addresses, switched back and forth thousands of
/// times: entered through a static call per bank and through one indirect jump shared by both.
/// The right bank's code must run every time, and the static links must survive the switches
/// (a link stays valid whenever its target page maps the same bank again).
#[test]
fn bank_switches_back_and_forth_keep_their_links() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 4 * 0x4000];
    // Bank 0: $8000 INC $0300 / JMP $8100; $8100 INC $0301 / RTS.
    prg[..6].copy_from_slice(&[0xEE, 0x00, 0x03, 0x4C, 0x00, 0x81]);
    prg[0x100..0x104].copy_from_slice(&[0xEE, 0x01, 0x03, 0x60]);
    // Bank 1: $8000 INC $0302 / INC $0302 / JMP $8100; $8100 DEC $0303 / RTS.
    prg[0x4000..0x4009].copy_from_slice(&[0xEE, 0x02, 0x03, 0xEE, 0x02, 0x03, 0x4C, 0x00, 0x81]);
    prg[0x4100..0x4104].copy_from_slice(&[0xCE, 0x03, 0x03, 0x60]);
    let fixed = 3 * 0x4000;
    let main = [
        0xA9, 0x00, 0x85, 0x10, // E000 LDA #$00 / STA $10
        0xA9, 0x80, 0x85, 0x11, // E004 LDA #$80 / STA $11    ; ($0010) = $8000
        0xA9, 0x00, 0x8D, 0x00, 0xFF, // E008 LDA #$00 / STA $FF00 ; bank 0
        0x20, 0x00, 0x80, // E00D JSR $8000
        0xA9, 0x01, 0x8D, 0x01, 0xFF, // E010 LDA #$01 / STA $FF01 ; bank 1
        0x20, 0x00, 0x80, // E015 JSR $8000
        0xA9, 0x00, 0x8D, 0x00, 0xFF, // E018 bank 0
        0x20, 0x40, 0xE0, // E01D JSR $E040
        0xA9, 0x01, 0x8D, 0x01, 0xFF, // E020 bank 1
        0x20, 0x40, 0xE0, // E025 JSR $E040
        0xEE, 0x10, 0x03, // E028 INC $0310
        0x4C, 0x08, 0xE0, // E02B JMP $E008
    ];
    prg[fixed + 0x2000..][..main.len()].copy_from_slice(&main);
    prg[fixed + 0x2040..][..3].copy_from_slice(&[0x6C, 0x10, 0x00]); // E040 JMP ($0010)
    prg[fixed + 0x2050] = 0x40; // E050 RTI
    for n in 0..0xFAu8 {
        prg[fixed + 0x3F00 + usize::from(n)] = n; // bus conflicts: $FF00+n holds n
    }
    prg[fixed + 0x3FFA..].copy_from_slice(&[0x50, 0xE0, 0x00, 0xE0, 0x50, 0xE0]);
    let cart = uxrom_cart(&prg, 2);
    // The program does what it says: after three rounds each routine ran twice per round.
    let mut nes = Nes::new(&cart).unwrap();
    while nes.bus.peek(0x0310) != 3 {
        nes.step();
    }
    let counters: Vec<u8> = (0x0300..0x0304).map(|a| nes.bus.peek(a)).collect();
    assert_eq!(counters, [6, 6, 12, 250]);

    let s = lockstep(&cart, 60, |_| 0, "bank switches back and forth");
    assert!(s.links < 64, "links redone after bank switches: {s:?}");
}

/// Mapper 93 and 89 bank switches under running code, and CHR-RAM enable writes (mapper 93) or
/// CHR-ROM bank and CIRAM page switches (mapper 89) while the background renders. Each of the
/// eight banks has a routine at $8000 that switches its own bank and the rest through a fastmem
/// store (`STA ($F0),Y`), then goes on in the new bank; the NMI handler does the same with a
/// static store under whatever code it interrupted. The boards always have bus conflicts.
#[test]
fn sunsoft2_switches_and_chr_enable_match_interpreter() {
    if !Jit::supported() {
        return;
    }
    // The routine's step and mask, and the NMI handler's mask: on mapper 89 they reach every
    // latch bit, and all of the routine's latches lie in the table at $FF00.
    for (mapper, step, mask, nmi_mask) in [(93u8, 0x31u8, 0x71u8, 0x71u8), (89, 0x39, 0xFF, 0xEF)] {
        sunsoft2_switches_match_interpreter(mapper, step, mask, nmi_mask);
    }
}

fn sunsoft2_switches_match_interpreter(mapper: u8, step: u8, mask: u8, nmi_mask: u8) {
    const BANKS: usize = 8;
    let mut prg = vec![0xEA; BANKS * 0x4000];
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let routine = [
            0xEE, b, 0x03,                // 00 INC $0300+b
            0xA5, 0x10, 0x18, 0x69, step, // 03 LDA $10 CLC ADC #step
            0x29, mask, 0x85, 0x10, 0xA8, // 08 AND #mask STA $10 TAY
            0xB1, 0xF0,                   // 0D LDA ($F0),Y
            0x91, 0xF0,                   // 0F STA ($F0),Y   ; latch Y: bank Y >> 4
            0xEE, 0x10 + b, 0x03,         // 11 INC $0310+b (in the new bank)
            0x60,                         // 14 RTS
        ];
        bank[..routine.len()].copy_from_slice(&routine);
    }
    // In the last bank after its routine, which shows at $C000 too.
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0,       // LDA #$00 / STA $F0
        0xA9, 0xFF, 0x85, 0xF1,       // LDA #$FF / STA $F1   ; ($F0) -> table at $FF00
        0xA9, 0x01, 0x85, 0x10,       // LDA #$01 / STA $10
        0x8D, 0x01, 0xFF,             // STA $FF01            ; bank 0, CHR-RAM on
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x00, 0x8D, 0x06, 0x20, 0x8D, 0x06, 0x20, // $2006 = $0000
        0xA0, 0x20, 0xA2, 0x00,       // LDY #$20 LDX #0
        0x8A, 0x49, 0xA5, 0x8D, 0x07, 0x20, // TXA EOR #$A5 STA $2007 ; patterns
        0xE8, 0xD0, 0xF7,             // INX BNE
        0x88, 0xD0, 0xF4,             // DEY BNE
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA0, 0x04,                   // LDY #4 (X is 0)
        0x8A, 0x8D, 0x07, 0x20,       // TXA STA $2007        ; tiles and attributes
        0xE8, 0xD0, 0xF9,             // INX BNE
        0x88, 0xD0, 0xF6,             // DEY BNE
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x80, 0x8D, 0x00, 0x20, // LDA #$80 / STA $2000 ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
    ]);
    let main = 0xC100 + code.len() as u16;
    let [main_lo, main_hi] = main.to_le_bytes();
    #[rustfmt::skip]
    code.extend([
        0x20, 0x00, 0x80,             // JSR $8000
        0x4C, main_lo, main_hi,       // JMP main
    ]);
    let nmi = 0xC100 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,             // PHA TXA PHA
        0xEE, 0x00, 0x04,             // INC $0400
        0xAD, 0x00, 0x04, 0x29, nmi_mask, 0xAA, // LDA $0400 AND #nmi_mask TAX
        0xBD, 0x00, 0xFF,             // LDA $FF00,X
        0x9D, 0x00, 0xFF,             // STA $FF00,X        ; static store
        0x68, 0xAA, 0x68, 0x40,       // PLA TAX PLA RTI
    ]);
    let fixed = (BANKS - 1) * 0x4000;
    prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
    for n in 0..0xF0u8 {
        prg[fixed + 0x3F00 + usize::from(n)] = n;
    }
    let [nmi_lo, nmi_hi] = nmi.to_le_bytes();
    prg[fixed + 0x3FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xC1, nmi_lo, nmi_hi]);
    let cart = sunsoft2_cart(&prg, mapper);
    // The program does what it says: the routine ran in every bank and went on in every bank,
    // and the NMI handler ran (filling the CHR-RAM takes the first five frames).
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    assert!(
        (0..8).all(|b| nes.bus.peek(0x0300 + b) != 0 && nes.bus.peek(0x0310 + b) != 0),
        "mapper {mapper}: every bank"
    );
    assert!(nes.bus.peek(0x0400) >= 2, "mapper {mapper}: the NMI");

    let s = lockstep(&cart, 120, |_| 0, &format!("mapper {mapper} switches under running code"));
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "mapper {mapper}: {s:?}");
}

/// AxROM switches all of $8000-$FFFF, so every switch replaces the code doing it
/// ([`latch_switches_replace_the_running_code`]), and the nametable page with it. Bus conflicts
/// on.
#[test]
fn axrom_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    latch_switches_replace_the_running_code(|prg| axrom_cart(prg, 2), "AxROM switches under running code");
}

/// BNROM switches all of $8000-$FFFF, as AxROM does without the nametable page
/// ([`latch_switches_replace_the_running_code`]). The board always has bus conflicts.
#[test]
fn bnrom_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    latch_switches_replace_the_running_code(bnrom_cart, "BNROM switches under running code");
}

/// The NINA-001's registers on top of its PRG-RAM, which the arena maps read-only in their 2 KiB
/// page, under compiled code while the background renders. Both PRG banks hold the same program
/// and their number at $FFF1. It copies a routine that reads $7FFD back, switches to the other
/// PRG bank and reads its number to $7460 (as Impossible Mission II puts its own) and to $7F40,
/// in the registers' page, and the main loop calls both, writes $7FFE with a static store, $7FFF
/// with a read-modify-write, and $7FE0-$7FFF through a pointer (`STA ($F0),Y`), $7FFD included.
/// The NMI handler writes $7FFF and flips the background between the pattern tables under
/// whatever code it interrupted, the routines included. Stores to the registers' page fault and
/// go to the board, which writes the RAM too.
#[test]
fn nina_registers_under_compiled_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let routine = [
        0xAD, 0xFD, 0x7F,             // LDA $7FFD
        0x49, 0x01,                   // EOR #$01
        0x8D, 0xFD, 0x7F,             // STA $7FFD        ; the other PRG bank
        0xAD, 0xF1, 0xFF,             // LDA $FFF1        ; its number
        0x9D, 0x00, 0x05,             // STA $0500,X
        0x60,                         // RTS
    ];
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA2, routine.len() as u8 - 1, // LDX #len-1
        0xBD, 0x00, 0x90,             // LDA $9000,X
        0x9D, 0x60, 0x74,             // STA $7460,X
        0x9D, 0x40, 0x7F,             // STA $7F40,X
        0xCA, 0x10, 0xF4,             // DEX / BPL
        0xA9, 0xE0, 0x85, 0xF0,       // LDA #$E0 / STA $F0
        0xA9, 0x7F, 0x85, 0xF1,       // LDA #$7F / STA $F1   ; ($F0) -> $7FE0
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA0, 0x04, 0xA2, 0x00, // LDY #4 LDX #0
        0x8A, 0x8D, 0x07, 0x20, // TXA STA $2007       ; tiles and attributes
        0xE8, 0xD0, 0xF9, // INX BNE
        0x88, 0xD0, 0xF6, // DEY BNE
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x80, 0x8D, 0x00, 0x20, // LDA #$80 / STA $2000 ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
    ]);
    let main = 0x8000 + code.len() as u16;
    let [main_lo, main_hi] = main.to_le_bytes();
    #[rustfmt::skip]
    code.extend([
        0xEE, 0x00, 0x03, // INC $0300            ; rounds of the loop
        0x20, 0x60, 0x74, // JSR $7460
        0x20, 0x40, 0x7F, // JSR $7F40
        0x8A, 0x8D, 0xFE, 0x7F, // TXA / STA $7FFE    ; static store
        0xEE, 0xFF, 0x7F, // INC $7FFF            ; read-modify-write
        0x29, 0x1F, 0xA8, 0x4A, // AND #$1F TAY LSR A
        0x91, 0xF0, // STA ($F0),Y         ; fastmem store, $7FFD included
        0xE8, // INX
        0x4C, main_lo, main_hi, // JMP main
    ]);
    let nmi = 0x8000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xAD, 0x00, 0x04, 0x8D, 0xFF, 0x7F, // LDA $0400 / STA $7FFF
        0x29, 0x01, 0x0A, 0x0A, 0x0A, 0x0A, // AND #$01 ASL ASL ASL ASL
        0x09, 0x80, 0x8D, 0x00, 0x20, // ORA #$80 / STA $2000 ; background table flips
        0x68, // PLA
        0x40, // RTI
    ]);
    let mut prg = vec![0xEA; 0x10000];
    let [nmi_lo, nmi_hi] = nmi.to_le_bytes();
    for (b, bank) in prg.chunks_mut(0x8000).enumerate() {
        bank[..code.len()].copy_from_slice(&code);
        bank[0x1000..][..routine.len()].copy_from_slice(&routine);
        bank[0x7FF1] = b as u8;
        bank[0x7FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0x80, nmi_lo, nmi_hi]);
    }
    let cart = nina_cart(&prg);
    let what = "NINA-001 registers under compiled code";
    // The program does what it says: the loop and the NMI ran, and the routines saw both banks.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    assert!(nes.bus.peek(0x0300) != 0 && nes.bus.peek(0x0400) >= 2, "{what}: the loop and the NMI ran");
    let seen: Vec<u8> = (0..0x100).map(|x| nes.bus.peek(0x0500 + x)).collect();
    assert!(seen.contains(&0) && seen.contains(&1), "{what}: both banks");
    let s = lockstep(&cart, 120, |_| 0, what);
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
}

/// Switches of a latch at $8000-$FFFF whose bits 0-1 select the 32 KiB bank at $8000-$FFFF, on
/// the four-bank cartridge that `cart` builds around the program, so that every switch replaces
/// the code doing it. Each bank has its own code at $C000 (counting where it runs) that
/// switches banks through a fastmem store (`STA ($F0),Y`) and then through a static store,
/// which the frontend hands to the interpreter; the NMI handler switches under whatever code it
/// interrupted. The values come from a table at $FF00 that holds each one, for boards with bus
/// conflicts; bit 4 changes too, AxROM's nametable page.
fn latch_switches_replace_the_running_code(cart: fn(&[u8]) -> Cartridge, what: &str) {
    const BANKS: usize = 4;
    let mut prg = vec![0xEA; BANKS * 0x8000];
    for (b, bank) in prg.chunks_mut(0x8000).enumerate() {
        let b = b as u8;
        let mut own = [
            0xEE, 0x00, 0x03, // C000 INC $0300+b
            0x98, 0x18, 0x69, 0x0D, 0x29, 0x13, 0xA8, // C003 TYA CLC ADC #$0D AND #$13 TAY
            0xB1, 0xF0, // C00A LDA ($F0),Y
            0x91, 0xF0, // C00C STA ($F0),Y        ; bank Y & 3, page Y >> 4
            0xEE, 0x10, 0x03, // C00E INC $0310+b (in the new bank)
            0xA9, 0x01, 0x8D, 0x01, 0xFF, // C011 LDA #$01 / STA $FF01 ; bank 1, page 0
            0xEE, 0x20, 0x03, // C016 INC $0320+b (bank 1's code)
            0x4C, 0x00, 0xC0, // C019 JMP $C000
        ];
        for operand in [1, 15, 23] {
            own[operand] += b;
        }
        bank[0x4000..][..own.len()].copy_from_slice(&own);
        let common = [
            0xA9, 0x00, 0x85, 0xF0, // E000 LDA #$00 / STA $F0
            0xA9, 0xFF, 0x85, 0xF1, // E004 LDA #$FF / STA $F1   ; ($F0) -> table at $FF00
            0xA9, 0x80, 0x8D, 0x00, 0x20, // E008 LDA #$80 / STA $2000 ; NMI on
            0xA0, 0x00, // E00D LDY #$00
            0x4C, 0x00, 0xC0, // E00F JMP $C000
            0x48, // E012 NMI: PHA
            0xEE, 0x00, 0x04, // E013 INC $0400
            0xA9, 0x12, 0x8D, 0x12, 0xFF, // E016 LDA #$12 / STA $FF12 ; bank 2, page 1
            0x68, // E01B PLA
            0x40, // E01C RTI
        ];
        bank[0x6000..][..common.len()].copy_from_slice(&common);
        for n in 0..0xFAu8 {
            bank[0x7F00 + usize::from(n)] = n;
        }
        bank[0x7FFA..].copy_from_slice(&[0x12, 0xE0, 0x00, 0xE0, 0x1C, 0xE0]);
    }
    let cart = cart(&prg);
    // The program does what it says: after the first round, the loop starts in bank 1 or
    // (after an NMI) bank 2, and every bank was switched to.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..3 {
        nes.run_frame();
    }
    let counts: Vec<u8> = (0..4).map(|b| nes.bus.peek(0x0300 + b)).collect();
    assert_eq!((counts[0], counts[3]), (1, 0), "loop starts: {counts:?}");
    assert!((0..4).all(|b| nes.bus.peek(0x0310 + b) != 0), "switch targets");
    assert!(nes.bus.peek(0x0400) >= 2, "NMIs");

    let s = lockstep(&cart, 120, |_| 0, what);
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
}

/// GxROM switches all of $8000-$FFFF together with the CHR bank, like AxROM with its
/// nametable page: each bank has its own code at $C000 (counting where it runs) that switches
/// through a fastmem store (`STA ($F2),Y`) and then through a static store, and the NMI
/// handler switches under whatever code it interrupted. The background is on, so the CHR
/// switches show. The board always has bus conflicts.
#[test]
fn gxrom_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    switches_replace_the_running_code(gxrom_cart, 0xFF, "GxROM switches under running code");
}

/// Mapper 140 runs the program of [`gxrom_switches_replace_the_running_code`] with its latch at
/// $6000-$7FFF, where nothing is mapped: no bus conflicts, and its stores fault in fastmem.
#[test]
fn jaleco140_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    switches_replace_the_running_code(jaleco140_cart, 0x60, "mapper 140 switches under running code");
}

/// Mapper 86 runs the program of [`gxrom_switches_replace_the_running_code`] with its register
/// at $6000-$6FFF, where nothing is mapped: no bus conflicts, and its stores fault in fastmem.
#[test]
fn jaleco86_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    switches_replace_the_running_code(jaleco86_cart, 0x60, "mapper 86 switches under running code");
}

/// The program of [`gxrom_switches_replace_the_running_code`] on the cartridge that `cart`
/// builds around it, with the latch written in page `latch_hi`: the values come from a table
/// at $FF00 that holds each one, which GxROM's bus conflicts need.
fn switches_replace_the_running_code(cart: fn(&[u8]) -> Cartridge, latch_hi: u8, what: &str) {
    const BANKS: usize = 4;
    let mut prg = vec![0xEA; BANKS * 0x8000];
    #[rustfmt::skip]
    let mut common = vec![
        0xA9, 0x00, 0x85, 0xF0, // LDA #$00 / STA $F0
        0xA9, 0xFF, 0x85, 0xF1, // LDA #$FF / STA $F1   ; ($F0) -> table at $FF00
        0x2C, 0x02, 0x20, 0x10, 0xFB, // E008 BIT $2002 / BPL $E008
        0x2C, 0x02, 0x20, 0x10, 0xFB, // E00D BIT $2002 / BPL $E00D
        0xA9, 0x00, 0x85, 0xF2, // LDA #$00 / STA $F2
        0xA9, latch_hi, 0x85, 0xF3, // LDA #latch_hi / STA $F3 ; ($F2) -> the latch
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        common.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    common.extend([
        0xA9, 0x80, 0x8D, 0x00, 0x20, // LDA #$80 / STA $2000 ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0xC0, // JMP $C000
    ]);
    let nmi = 0xE000 + common.len() as u16;
    #[rustfmt::skip]
    common.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xA9, 0x22, 0x8D, 0x22, latch_hi, // LDA #$22 / STA latch+$22 ; PRG bank 2, CHR bank 2
        0x68, // PLA
    ]);
    let rti = 0xE000 + common.len() as u16;
    common.push(0x40);
    for (b, bank) in prg.chunks_mut(0x8000).enumerate() {
        let b = b as u8;
        let mut own = [
            0xEE, 0x00, 0x03, // C000 INC $0300+b
            0x98, 0x18, 0x69, 0x0D, 0x29, 0x33, 0xA8, // C003 TYA CLC ADC #$0D AND #$33 TAY
            0xB1, 0xF0, // C00A LDA ($F0),Y
            0x91, 0xF2, // C00C STA ($F2),Y        ; PRG bank Y >> 4, CHR bank Y & 3
            0xEE, 0x10, 0x03, // C00E INC $0310+b (in the new bank)
            0xA9, 0x10, 0x8D, 0x10, latch_hi, // C011 LDA #$10 / STA latch+$10 ; PRG bank 1, CHR bank 0
            0xEE, 0x20, 0x03, // C016 INC $0320+b (bank 1's code)
            0x4C, 0x00, 0xC0, // C019 JMP $C000
        ];
        for operand in [1, 15, 23] {
            own[operand] += b;
        }
        bank[0x4000..][..own.len()].copy_from_slice(&own);
        bank[0x6000..][..common.len()].copy_from_slice(&common);
        for n in 0..0xFAu8 {
            bank[0x7F00 + usize::from(n)] = n;
        }
        let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
        bank[0x7FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE0, rti_lo, rti_hi]);
    }
    let cart = cart(&prg);
    // The program does what it says: after the first round, the loop starts in bank 1 or
    // (after an NMI) bank 2, and every bank was switched to.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let counts: Vec<u8> = (0..4).map(|b| nes.bus.peek(0x0300 + b)).collect();
    assert_eq!((counts[0], counts[3]), (1, 0), "loop starts: {counts:?}");
    assert!((0..4).all(|b| nes.bus.peek(0x0310 + b) != 0), "switch targets");
    assert!(nes.bus.peek(0x0400) >= 2, "NMIs");

    let s = lockstep(&cart, 120, |_| 0, what);
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
}

/// Mapper 185: the main loop writes the CHR-ROM's chip selects through a fastmem store
/// (`STA ($F0),Y`) while the background renders, and the NMI handler latches the next value
/// with a static store and reads PPU $1F20 through $2007 into $0300 plus that value: open bus
/// while the CHR-ROM is off. Without a submapper, the handler's first two reads see no
/// CHR-ROM and the later ones do.
#[test]
fn cnrom185_chip_selects_and_ppudata_reads_match_interpreter() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0,       // LDA #$00 / STA $F0
        0xA9, 0xFF, 0x85, 0xF1,       // LDA #$FF / STA $F1   ; ($F0) -> table at $FF00
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL *-3
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL *-3
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x80, 0x8D, 0x00, 0x20, // LDA #$80 / STA $2000 ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00,                   // LDY #$00
    ]);
    let [main_lo, main_hi] = (0x8000 + code.len() as u16).to_le_bytes();
    #[rustfmt::skip]
    code.extend([
        0x98, 0x18, 0x69, 0x05, 0x29, 0x03, 0xA8, // TYA CLC ADC #5 AND #3 TAY
        0xB1, 0xF0,                   // LDA ($F0),Y
        0x91, 0xF0,                   // STA ($F0),Y        ; chip select Y
        0xEE, 0x10, 0x03,             // INC $0310
        0x4C, main_lo, main_hi,       // JMP main
    ]);
    let nmi = 0x8000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,             // PHA TXA PHA
        0xEE, 0x00, 0x04,             // INC $0400
        0xAD, 0x00, 0x04, 0x29, 0x03, 0xAA, // LDA $0400 AND #3 TAX
        0xBD, 0x00, 0xFF,             // LDA $FF00,X
        0x9D, 0x00, 0xFF,             // STA $FF00,X        ; chip select X
        0xA9, 0x1F, 0x8D, 0x06, 0x20, 0xA9, 0x20, 0x8D, 0x06, 0x20, // $2006 = $1F20
        0xAD, 0x07, 0x20,             // LDA $2007          ; fills the read buffer
        0xAD, 0x07, 0x20,             // LDA $2007
        0x9D, 0x00, 0x03,             // STA $0300,X
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0x68, 0xAA, 0x68, 0x40,       // PLA TAX PLA RTI
    ]);
    let mut prg = vec![0xEA; 0x8000];
    prg[..code.len()].copy_from_slice(&code);
    for n in 0..0xF0u8 {
        prg[0x7F00 + usize::from(n)] = n;
    }
    prg[0x7FF0] = 0x40; // $FFF0 RTI
    let [nmi_lo, nmi_hi] = nmi.to_le_bytes();
    prg[0x7FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0x80, 0xF0, 0xFF]);

    // The program does what it says: on submapper 5, only chip select 1 reads the CHR-ROM.
    let chr_1f20 = (0x1F20u32 * 7 + (0x1F20 >> 4)) as u8;
    let mut nes = Nes::new(&cnrom185_cart(&prg, 5)).unwrap();
    for _ in 0..8 {
        nes.run_frame();
    }
    let reads: Vec<u8> = (0..4).map(|x| nes.bus.peek(0x0300 + x)).collect();
    assert_eq!(reads, [0x20, chr_1f20, 0x20, 0x20], "reads of $1F20 by chip select");
    assert!(nes.bus.peek(0x0400) >= 4 && nes.bus.peek(0x0310) != 0, "NMIs and main loop");

    for sub in [0, 4, 5, 6, 7] {
        let s = lockstep(&cnrom185_cart(&prg, sub), 60, |_| 0, &format!("mapper 185 submapper {sub}"));
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
    }
}

/// The MMC2 and MMC4 switch the bank at $8000 under the code running there: each bank has
/// its own code at $8000 (counting where it runs) that switches through a fastmem store
/// (`STA ($F0),Y`) and then through a static store, and the NMI handler switches PRG and CHR
/// banks under whatever code it interrupted. The background shows tiles $FD and $FE, whose
/// fetches switch CHR banks too.
#[test]
fn mmc2_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut common = vec![
        0xA9, 0x00, 0x85, 0xF0, // LDA #$00 / STA $F0
        0xA9, 0xA0, 0x85, 0xF1, // LDA #$A0 / STA $F1   ; ($F0) -> $A000
        0x2C, 0x02, 0x20, 0x10, 0xFB, // E008 BIT $2002 / BPL $E008
        0x2C, 0x02, 0x20, 0x10, 0xFB, // E00D BIT $2002 / BPL $E00D
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        common.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    common.extend([
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA0, 0x04, 0xA2, 0x00, // LDY #$04 / LDX #$00
        0x8A, 0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xF9, // TXA / STA $2007 / INX / BNE: tiles 0-255
        0x88, 0xD0, 0xF6, // DEY / BNE
        0xA9, 0x90, 0x8D, 0x00, 0x20, // LDA #$90 / STA $2000 ; NMI on, background from $1000
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0x80, // JMP $8000
    ]);
    let nmi = 0xE000 + common.len() as u16;
    #[rustfmt::skip]
    common.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xAD, 0x00, 0x04, 0x8D, 0x00, 0xD0, // LDA $0400 / STA $D000
        0x49, 0x03, 0x8D, 0x00, 0xE0, // EOR #$03 / STA $E000
        0xA9, 0x02, 0x8D, 0x00, 0xA0, // LDA #$02 / STA $A000 ; PRG bank 2
        0x68, // PLA
    ]);
    let rti = 0xE000 + common.len() as u16;
    common.push(0x40);
    for mapper in [9u8, 10] {
        let bank_size = if mapper == 9 { 0x2000 } else { 0x4000 };
        let mut prg = vec![0xEA; 0x20000];
        for b in 0..4u8 {
            let mut own = [
                0xEE, 0x00, 0x03, // 8000 INC $0300+b
                0x98, 0x18, 0x69, 0x01, 0x29, 0x03, 0xA8, // 8003 TYA CLC ADC #$01 AND #$03 TAY
                0x98, 0x91, 0xF0, // 800A TYA / STA ($F0),Y ; PRG bank Y
                0xEE, 0x10, 0x03, // 800D INC $0310+b (in the new bank)
                0xA9, 0x01, 0x8D, 0x00, 0xA0, // 8010 LDA #$01 / STA $A000 ; PRG bank 1
                0xEE, 0x20, 0x03, // 8015 INC $0320+b (bank 1's code)
                0x4C, 0x00, 0x80, // 8018 JMP $8000
            ];
            for operand in [1, 14, 22] {
                own[operand] += b;
            }
            prg[usize::from(b) * bank_size..][..own.len()].copy_from_slice(&own);
        }
        prg[0x1E000..][..common.len()].copy_from_slice(&common);
        let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
        prg[0x1FFFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE0, rti_lo, rti_hi]);
        let cart = mmc2_cart(&prg, mapper);
        // The program does what it says: every bank was switched to, and NMIs came.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        assert!((0..4).all(|b| nes.bus.peek(0x0310 + b) != 0), "mapper {mapper}: switch targets");
        assert!(nes.bus.peek(0x0400) >= 2, "mapper {mapper}: NMIs");

        let s = lockstep(&cart, 120, |_| 0, "MMC2/MMC4 switches under running code");
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "mapper {mapper}: {s:?}");
    }
}

/// The VRC1 switches the bank at $8000 under the code running there: each bank has its own
/// code at $8000 (counting where it runs) that switches through a fastmem store
/// (`STA ($F0),Y`) and then through a static store, and the NMI handler switches all three PRG
/// windows, reading from those at $A000 and $C000, and the CHR banks and the mirroring, under
/// whatever code it interrupted.
#[test]
fn vrc1_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut common = vec![
        0xA9, 0x00, 0x85, 0xF0, // LDA #$00 / STA $F0
        0xA9, 0x80, 0x85, 0xF1, // LDA #$80 / STA $F1   ; ($F0) -> $8000
        0x2C, 0x02, 0x20, 0x10, 0xFB, // E008 BIT $2002 / BPL $E008
        0x2C, 0x02, 0x20, 0x10, 0xFB, // E00D BIT $2002 / BPL $E00D
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        common.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    common.extend([
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA0, 0x08, 0xA2, 0x00, // LDY #$08 / LDX #$00
        0x8A, 0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xF9, // TXA / STA $2007 / INX / BNE: tiles 0-255
        0x88, 0xD0, 0xF6, // DEY / BNE
        0xA9, 0x90, 0x8D, 0x00, 0x20, // LDA #$90 / STA $2000 ; NMI on, background from $1000
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0x80, // JMP $8000
    ]);
    let nmi = 0xE000 + common.len() as u16;
    #[rustfmt::skip]
    common.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xAD, 0x00, 0x04, 0x8D, 0x00, 0xE0, // LDA $0400 / STA $E000
        0x49, 0x03, 0x8D, 0x00, 0xF0, // EOR #$03 / STA $F000
        0x8D, 0x00, 0x90, // STA $9000 ; mirroring, CHR bits 4
        0x8D, 0x00, 0xA0, 0x8D, 0x00, 0xC0, // STA $A000 / STA $C000
        0xAD, 0x00, 0xA1, 0x8D, 0x01, 0x04, // LDA $A100 / STA $0401
        0xAD, 0x00, 0xC1, 0x8D, 0x02, 0x04, // LDA $C100 / STA $0402
        0xA9, 0x02, 0x8D, 0x00, 0x80, // LDA #$02 / STA $8000 ; PRG bank 2
        0x68, // PLA
    ]);
    let rti = 0xE000 + common.len() as u16;
    common.push(0x40);
    let mut prg = vec![0xEA; 0x20000];
    for b in 0..16u8 {
        prg[usize::from(b) * 0x2000 + 0x100] = b;
    }
    for b in 0..4u8 {
        let mut own = [
            0xEE, 0x00, 0x03, // 8000 INC $0300+b
            0x98, 0x18, 0x69, 0x01, 0x29, 0x03, 0xA8, // 8003 TYA CLC ADC #$01 AND #$03 TAY
            0x98, 0x91, 0xF0, // 800A TYA / STA ($F0),Y ; PRG bank Y
            0xEE, 0x10, 0x03, // 800D INC $0310+b (in the new bank)
            0xA9, 0x01, 0x8D, 0x00, 0x80, // 8010 LDA #$01 / STA $8000 ; PRG bank 1
            0xEE, 0x20, 0x03, // 8015 INC $0320+b (bank 1's code)
            0x4C, 0x00, 0x80, // 8018 JMP $8000
        ];
        for operand in [1, 14, 22] {
            own[operand] += b;
        }
        prg[usize::from(b) * 0x2000..][..own.len()].copy_from_slice(&own);
    }
    prg[0x1E000..][..common.len()].copy_from_slice(&common);
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    prg[0x1FFFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE0, rti_lo, rti_hi]);
    for four_screen in [false, true] {
        let cart = vrc1_cart(&prg, four_screen);
        // The program does what it says: every bank was switched to, and NMIs came and read
        // the banks they switched to.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        assert!((0..4).all(|b| nes.bus.peek(0x0310 + b) != 0), "switch targets");
        let nmis = nes.bus.peek(0x0400);
        assert!(nmis >= 2, "NMIs");
        assert_eq!([0x0401, 0x0402].map(|a| nes.bus.peek(a)), [(nmis ^ 3) & 0x0F; 2], "banks read");

        let s = lockstep(&cart, 120, |_| 0, "VRC1 switches under running code");
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
    }
}

/// MMC5 code in PRG-RAM mapped at $8000: routines in two RAM banks are called alternately
/// while the bank at $8000 switches under them, and rewritten through the other window onto
/// the same RAM ($6000) between calls. Compiled code must follow both.
#[test]
fn mmc5_code_in_banked_prg_ram() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x10000];
    #[rustfmt::skip]
    let main = [
        0xA9, 0x02, 0x8D, 0x02, 0x51, // E000 LDA #$02 / STA $5102
        0xA9, 0x01, 0x8D, 0x03, 0x51, // E005 LDA #$01 / STA $5103   ; PRG-RAM writable
        0xA2, 0x01,                   // E00A LDX #$01
        0x8E, 0x13, 0x51,             // E00C STX $5113             ; copy routine X to RAM bank X
        0xA0, 0x08,                   // E00F LDY #$08
        0xB9, 0x00, 0xF0,             // E011 LDA $F000,Y
        0x99, 0x00, 0x60,             // E014 STA $6000,Y
        0x88, 0x10, 0xF7,             // E017 DEY / BPL $E011
        0x8E, 0x01, 0x60,             // E01A STX $6001             ; INC $0300+X
        0xCA, 0x10, 0xEC,             // E01D DEX / BPL $E00C
        0xA2, 0x00,                   // E020 LDX #$00
        0x8E, 0x14, 0x51,             // E022 STX $5114             ; RAM bank X at $8000
        0x8E, 0x13, 0x51,             // E025 STX $5113             ; and at $6000
        0x20, 0x00, 0x80,             // E028 JSR $8000
        0xEE, 0x04, 0x60,             // E02B INC $6004             ; rewrite the LDA #n
        0x8A, 0x49, 0x01, 0xAA,       // E02E TXA / EOR #$01 / TAX
        0x4C, 0x22, 0xE0,             // E032 JMP $E022
    ];
    let last = 0xE000;
    prg[last..last + main.len()].copy_from_slice(&main);
    // $F000: INC $0300 / LDA #$00 / STA $0310,X / RTS (the copy patches the INC's address).
    prg[last + 0x1000..last + 0x1009].copy_from_slice(&[0xEE, 0x00, 0x03, 0xA9, 0x00, 0x9D, 0x10, 0x03, 0x60]);
    prg[0xFFFA..].copy_from_slice(&[0x00, 0xE0, 0x00, 0xE0, 0x00, 0xE0]);
    let cart = mmc5_cart(&prg);
    // The program does what it says: the routines take turns, each storing its constant,
    // which goes up by one after every call. Stop at bank 0's third INC.
    let mut nes = Nes::new(&cart).unwrap();
    while nes.bus.peek(0x0300) < 3 {
        nes.step();
    }
    assert_eq!(nes.bus.peek(0x0301), 2);
    assert_eq!([nes.bus.peek(0x0310), nes.bus.peek(0x0311)], [1, 1], "constants after one rewrite");
    let s = lockstep(&cart, 30, |_| 0, "MMC5 code in banked PRG-RAM");
    assert!(s.self_modified > 0, "{s:?}");
}

/// The CPU-cycle IRQ of the Bandai boards interrupts compiled code: the handler logs where
/// each IRQ came in and restarts the counter with a latch that grows by one, so the IRQs sweep
/// over every cycle of the main loop. It also switches PRG and CHR banks under the loop.
#[test]
fn bandai_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    for (submapper, regs) in [(5u8, 0x8000u16), (4, 0x6000)] {
        let r = |n: u16| (regs + n).to_le_bytes();
        let mut prg = vec![0xEA; 0x20000];
        let [b, c, a, chr, prg_bank] = [r(0xB), r(0xC), r(0xA), r(0x4), r(0x8)];
        #[rustfmt::skip]
        let code = [
            0x78, 0xA2, 0xFF, 0x9A,           // C000 SEI LDX #$FF TXS
            0xA9, 0x40, 0x8D, 0x17, 0x40,     // C004 LDA #$40 STA $4017   ; no frame IRQ
            0xA9, 0x00, 0x8D, c[0], c[1],     // C009 LDA #0 STA r+C
            0xA9, 0x40, 0x8D, b[0], b[1],     // C00E LDA #$40 STA r+B
            0xA9, 0x01, 0x8D, a[0], a[1],     // C013 LDA #1 STA r+A
            0xA0, 0x00, 0x58,                 // C018 LDY #0 CLI
            0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // C01B INC $10 LDA $10 ADC $11
            0x85, 0x11, 0x45, 0x10, 0x0A,     // C021 STA $11 EOR $10 ASL A
            0x85, 0x12, 0xAD, 0x00, 0x80,     // C026 STA $12 LDA $8000
            0x85, 0x13, 0x4C, 0x1B, 0xC0,     // C02B STA $13 JMP $C01B
            // C030: IRQ handler
            0x48, 0x8A, 0x48,                 // PHA TXA PHA
            0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X           ; return address low
            0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
            0x98, 0x29, 0x3F, 0x09, 0x30,     // TYA AND #$3F ORA #$30
            0x8D, chr[0], chr[1],             // STA r+4
            0x8D, prg_bank[0], prg_bank[1],   // STA r+8
            0xA9, 0x00, 0x8D, a[0], a[1],     // LDA #0 STA r+A            ; ack and stop
            0x8D, c[0], c[1],                 // STA r+C
            0x98, 0x29, 0x3F, 0x09, 0x30,     // TYA AND #$3F ORA #$30
            0x8D, b[0], b[1],                 // STA r+B                   ; next latch/counter
            0xA9, 0x01, 0x8D, a[0], a[1],     // LDA #1 STA r+A            ; restart
            0x68, 0xAA, 0x68, 0x40,           // PLA TAX PLA RTI
        ];
        let last = prg.len() - 0x4000;
        prg[last..last + code.len()].copy_from_slice(&code);
        let end = prg.len();
        prg[end - 6..].copy_from_slice(&[0x1B, 0xC0, 0x00, 0xC0, 0x30, 0xC0]);
        let cart = bandai_cart(&prg, 16, submapper);
        let s = lockstep(&cart, 6, |_| 0, &format!("Bandai IRQ, submapper {submapper}"));
        assert!(s.dispatches > 1000, "{s:?}");
        // The log saw every instruction boundary of the loop.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
        assert!(entries.len() >= 9, "submapper {submapper}: {entries:02X?}");
    }
}

/// Indexed reads from ROM that cross a page dummy-read $7Fxx, which the Bandai boards answer
/// (EEPROM or open bus). Compiled code skips such reads, so they must not clock the board's
/// CPU-cycle counter: the engines would then hold the counter at different sync points. The
/// counter runs, expires and keeps running with its IRQ pending (masked by SEI). The reads
/// sit in a short block followed by a long one, so that events nearly always fall in the long
/// block and the instructions the JIT interprets before them are not the reads.
#[test]
fn bandai_dummy_reads_leave_the_cycle_counter_alone() {
    if !Jit::supported() {
        return;
    }
    for (submapper, regs) in [(5u8, 0x8000u16), (4, 0x6000)] {
        let r = |n: u16| (regs + n).to_le_bytes();
        let [b, c, a] = [r(0xB), r(0xC), r(0xA)];
        let mut prg = vec![0xEA; 0x20000];
        #[rustfmt::skip]
        let code = [
            0x78, 0xA2, 0x63,                 // C000 SEI LDX #$63
            0xA9, 0x00, 0x8D, b[0], b[1],     // C003 LDA #0 STA r+B
            0xA9, 0x80, 0x8D, c[0], c[1],     // C008 LDA #$80 STA r+C     ; 32 Ki cycles
            0xA9, 0x01, 0x8D, a[0], a[1],     // C00D LDA #1 STA r+A
            0xBD, 0xAC, 0x7F,                 // C012 LDA $7FAC,X          ; dummy read $7F0F
            0x3C, 0xAC, 0x7F,                 // C015 NOP $7FAC,X          ; again
            0x4C, 0x00, 0xC1,                 // C018 JMP $C100
        ];
        let last = prg.len() - 0x4000;
        prg[last..last + code.len()].copy_from_slice(&code);
        // C100: 40 x INC $10 (200 cycles), JMP $C012.
        let long = last + 0x100;
        for i in 0..40 {
            prg[long + 2 * i..long + 2 * i + 2].copy_from_slice(&[0xE6, 0x10]);
        }
        prg[long + 80..long + 83].copy_from_slice(&[0x4C, 0x12, 0xC0]);
        let end = prg.len();
        prg[end - 6..].copy_from_slice(&[0x00, 0xC0, 0x00, 0xC0, 0x00, 0xC0]);
        let s = lockstep(
            &bandai_cart(&prg, 16, submapper),
            6,
            |_| 0,
            &format!("Bandai dummy reads, submapper {submapper}"),
        );
        // About 10 000 instructions in all: the loop must have run compiled.
        assert!(s.interpreted < 500, "{s:?}");
    }
}

/// Compiled code polls the Datach's barcode reader, whose output depends on the cycle of each
/// read, while cards pass: it logs how many polls each level lasted, as the games do. The
/// CPU-cycle IRQ interrupts the loop, and an indexed read in it dummy-reads $7Fxx, where the
/// reader answers too.
#[test]
fn datach_barcode_reads_in_compiled_code() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x20000];
    #[rustfmt::skip]
    let code = [
        0x78, 0xA2, 0xFF, 0x9A,           // C000 SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // C004 LDA #$40 STA $4017   ; no frame IRQ
        0xA9, 0x00, 0x8D, 0x0B, 0x80,     // C009 LDA #0 STA $800B
        0xA9, 0x05, 0x8D, 0x0C, 0x80,     // C00E LDA #5 STA $800C     ; 1280 cycles
        0xA9, 0x01, 0x8D, 0x0A, 0x80,     // C013 LDA #1 STA $800A
        0xA0, 0x00, 0x58,                 // C018 LDY #0 CLI
        0xA2, 0x00,                       // C01B LDX #0
        0xAD, 0x00, 0x60,                 // C01D LDA $6000
        0x29, 0x08, 0xC5, 0x10,           // C020 AND #8 CMP $10
        0xD0, 0x09,                       // C024 BNE $C02F
        0xBD, 0xF0, 0x7F,                 // C026 LDA $7FF0,X          ; dummy read $7Fxx
        0xE8, 0xD0, 0xF2,                 // C029 INX BNE $C01D
        0x4C, 0x1B, 0xC0,                 // C02C JMP $C01B
        0x85, 0x10, 0x8A,                 // C02F STA $10 TXA
        0x99, 0x00, 0x03, 0xC8,           // C032 STA $0300,Y INY
        0x4C, 0x1B, 0xC0,                 // C036 JMP $C01B
        // C039: IRQ handler
        0x48, 0xE6, 0x11, 0xD0, 0x02,     // PHA INC $11 BNE
        0xE6, 0x12,                       // INC $12                   ; the count's high byte
        0x8D, 0x0A, 0x80,                 // STA $800A                 ; acknowledge, go on
        0x68, 0x40,                       // PLA RTI
    ];
    let last = prg.len() - 0x4000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[0x00, 0xC0, 0x00, 0xC0, 0x39, 0xC0]);
    let cart = datach_cart(&prg);
    let s = lockstep_doing(CHAINED, &cart, CARD_FRAMES, |_| 0, swipe_cards, "Datach barcode polls");
    assert!(s.dispatches > 1000, "{s:?}");
    // The log saw the bars of both cards: the second cut the first short.
    let mut nes = Nes::new(&cart).unwrap();
    for frame in 0..CARD_FRAMES {
        swipe_cards(frame, &mut nes);
        nes.run_frame();
    }
    let logged = (0..256u16).filter(|&i| nes.bus.peek(0x0300 + i) != 0).count();
    assert!(logged >= 60, "{logged} runs logged");
    let irqs = u16::from(nes.bus.peek(0x12)) << 8 | u16::from(nes.bus.peek(0x11));
    assert!(irqs > 100, "{irqs} IRQs");
}

/// The CPU-cycle IRQ of the Namco 163 interrupts compiled code: the handler logs where each
/// IRQ came in and restarts the counter one cycle closer to $7FFF each time, so the IRQs sweep
/// over every cycle of the main loop. The loop reads the running counter, the chip RAM (whose
/// channels run) and a switched PRG bank, and writes PRG-RAM that the handler protects and
/// unprotects in 2 KiB windows.
#[test]
fn namco163_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x20000];
    #[rustfmt::skip]
    let code = [
        0x78, 0xA2, 0xFF, 0x9A,           // E000 SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // E004 LDA #$40 STA $4017   ; no frame IRQ
        0x8D, 0x00, 0xF8,                 // E009 STA $F800            ; PRG-RAM writable
        0xA9, 0x00, 0x8D, 0x00, 0xE0,     // E00C LDA #0 STA $E000     ; sound on
        0xA9, 0xFF, 0x8D, 0x00, 0xF8,     // E011 LDA #$FF STA $F800   ; chip RAM $7F, auto-increment
        0xA9, 0x70, 0x8D, 0x00, 0x48,     // E016 LDA #$70 STA $4800   ; 8 channels
        0xA9, 0xF8, 0x8D, 0x00, 0xF8,     // E01B LDA #$F8 STA $F800
        0x8D, 0x00, 0x48,                 // E020 STA $4800            ; channel 8 frequency
        0xA9, 0x00, 0x8D, 0x00, 0x50,     // E023 LDA #0 STA $5000
        0xA9, 0xFE, 0x8D, 0x00, 0x58,     // E028 LDA #$FE STA $5800   ; counter $7E00, enabled
        0xA0, 0x00, 0x58,                 // E02D LDY #0 CLI
        0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // E030 INC $10 LDA $10 ADC $11
        0x85, 0x11, 0x45, 0x10, 0x0A,     // E036 STA $11 EOR $10 ASL A
        0x85, 0x12, 0xAD, 0x00, 0x80,     // E03B STA $12 LDA $8000
        0x85, 0x13, 0xAD, 0x00, 0x50,     // E040 STA $13 LDA $5000
        0x85, 0x14, 0xAD, 0x00, 0x48,     // E045 STA $14 LDA $4800
        0x85, 0x15, 0x8D, 0x10, 0x68,     // E04A STA $15 STA $6810
        0x4C, 0x30, 0xE0,                 // E04F JMP $E030
        // E052: IRQ handler
        0x48, 0x8A, 0x48,                 // PHA TXA PHA
        0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X           ; return address low
        0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
        0x98, 0x29, 0x3F,                 // TYA AND #$3F
        0x8D, 0x00, 0x50,                 // STA $5000                 ; acknowledge
        0xA9, 0xFE, 0x8D, 0x00, 0x58,     // LDA #$FE STA $5800        ; $7E00 + Y & $3F
        0x98, 0x29, 0x07,                 // TYA AND #7
        0x8D, 0x00, 0xE0, 0x8D, 0x00, 0x80, // STA $E000 STA $8000     ; PRG bank, CHR window 0
        0x98, 0x29, 0x4F,                 // TYA AND #$4F
        0x8D, 0x00, 0xF8,                 // STA $F800                 ; protection, chip RAM address
        0x68, 0xAA, 0x68, 0x40,           // PLA TAX PLA RTI
    ];
    let last = prg.len() - 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[0x7A, 0xE0, 0x00, 0xE0, 0x52, 0xE0]);
    for submapper in [5u8, 0] {
        let cart = namco163_cart(&prg, submapper);
        let s = lockstep(&cart, 6, |_| 0, &format!("Namco 163 IRQ, submapper {submapper}"));
        assert!(s.dispatches > 1000, "{s:?}");
        // The log saw every instruction boundary of the loop.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
        assert!(entries.len() >= 14, "submapper {submapper}: {entries:02X?}");
    }
}

/// Loops that wait for the Namco 163's counter, as Kaijuu Monogatari does for its split: the
/// JIT skips the iterations of the one polling $5800 while the high bits stay, and must leave
/// the counter clocked as far as the interpreter's reads do. The waits last 1 to 8 steps of the
/// high bits, the one polling $5000 cannot be skipped, and the NMI handler moves the counter
/// in the middle of some.
#[test]
fn namco163_counter_polls_are_skipped_exactly() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x20000];
    #[rustfmt::skip]
    let code = [
        0x78, 0xA2, 0xFF, 0x9A,           // E000 SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // E004 LDA #$40 STA $4017   ; no frame IRQ
        0xA9, 0x80, 0x8D, 0x00, 0x20,     // E009 LDA #$80 STA $2000   ; NMI on
        0xA9, 0x00, 0x8D, 0x00, 0x50,     // E00E LDA #0 STA $5000
        0xA5, 0x10, 0x29, 0x3F, 0x85, 0x11, // E013 LDA $10 AND #$3F STA $11
        0x09, 0x80, 0x8D, 0x00, 0x58,     // E019 ORA #$80 STA $5800   ; counter $11 * 256, enabled
        0xA5, 0x10, 0x29, 0x07, 0x38,     // E01E LDA $10 AND #7 SEC
        0x65, 0x11, 0x85, 0x11,           // E023 ADC $11 STA $11      ; 1 to 8 steps on
        0xAD, 0x00, 0x58, 0x29, 0x7F,     // E027 LDA $5800 AND #$7F
        0xC5, 0x11, 0x90, 0xF7,           // E02C CMP $11 BCC $E027    ; until the high bits
        0xAD, 0x00, 0x50, 0xC9, 0xF0,     // E030 LDA $5000 CMP #$F0
        0x90, 0xF9,                       // E035 BCC $E030            ; until the low byte
        0xE6, 0x10, 0x4C, 0x0E, 0xE0,     // E037 INC $10 JMP $E00E
        // E03C: NMI handler
        0x48, 0xE6, 0x12, 0xA5, 0x12,     // PHA INC $12 LDA $12
        0x8D, 0x00, 0x50, 0x68, 0x40,     // STA $5000 PLA RTI
    ];
    let last = prg.len() - 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[0x3C, 0xE0, 0x00, 0xE0, 0x3C, 0xE0]);
    let cart = namco163_cart(&prg, 2);
    let what = "Namco 163 counter polls";
    let s = lockstep(&cart, 6, |_| 0, what);
    assert!(s.skipped_insns > s.interpreted, "{what}: {s:?}");
    // Compared after every step, board included: the skipped reads clock the counter.
    let (mut reference, mut nes) = (Nes::new(&cart).unwrap(), Nes::new(&cart).unwrap());
    let mut jit = Jit::new(UNCHAINED).unwrap();
    for frame in 0..6 {
        if let Err(e) = lockstep::run_frame_compared(&mut reference, &mut nes, &mut jit) {
            panic!("{what}, step by step: frame {frame}: {e}");
        }
    }
    let (waits, nmis) = (nes.bus.peek(0x10), nes.bus.peek(0x12));
    assert!(waits > 50 && nmis >= 5, "{what}: {waits} waits, {nmis} NMIs");
}

/// The VRC4's IRQ counter in cycle mode interrupts compiled code: the handler logs where each
/// IRQ came in and restarts the counter one cycle sooner each time, so the IRQs sweep over
/// every cycle of the main loop. The handler also switches PRG and CHR banks, swap mode and
/// PRG-RAM, which the loop reads and writes.
#[test]
fn vrc4_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    // Wai Wai World 2, Crisis Force and Gradius II, and an image without a submapper.
    for (mapper, submapper, ram) in [(21u8, 1u8, 0x00u8), (23, 2, 0x05), (25, 1, 0x05), (25, 0, 0x70)] {
        let reg = |addr: u16| vrc4_reg(mapper, submapper, addr);
        let ([r9002_lo, r9002_hi], [f000_lo, f000_hi], [f001_lo, f001_hi]) = (reg(0x9002), reg(0xF000), reg(0xF001));
        let ([f002_lo, f002_hi], [f003_lo, f003_hi], [b001_lo, b001_hi]) = (reg(0xF002), reg(0xF003), reg(0xB001));
        #[rustfmt::skip]
        let mut code = vec![
            0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
            0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
            0xA9, 0x01, 0x8D, r9002_lo, r9002_hi, // LDA #1 STA $9002   ; PRG-RAM on
            0xA9, 0x00, 0x8D, f000_lo, f000_hi, // LDA #0 STA $F000    ; latch
            0x8D, f001_lo, f001_hi,           // STA $F001
            0xA9, 0x07, 0x8D, f002_lo, f002_hi, // LDA #7 STA $F002    ; cycle mode, enabled
            0xA0, 0x00, 0x58,                 // LDY #0 CLI
        ];
        let main = 0xE000 + code.len() as u16;
        let [main_lo, main_hi] = main.to_le_bytes();
        #[rustfmt::skip]
        code.extend([
            0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
            0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
            0x85, 0x12, 0xAD, 0x00, 0xA0,     // STA $12 LDA $A000
            0x85, 0x13, 0xAD, 0x10, 0x68,     // STA $13 LDA $6810
            0x85, 0x14, 0x8D, 0x10, 0x68,     // STA $14 STA $6810
            0xAD, 0x00, 0xC0, 0x85, 0x15,     // LDA $C000 STA $15
            0x4C, main_lo, main_hi,           // JMP main
        ]);
        let irq = 0xE000 + code.len() as u16;
        #[rustfmt::skip]
        code.extend([
            0x48, 0x8A, 0x48,                 // PHA TXA PHA
            0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
            0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
            0x98, 0x29, 0x3F,                 // TYA AND #$3F
            0x8D, f000_lo, f000_hi,           // STA $F000              ; 256 - Y & $3F cycles
            0x4A, 0x4A, 0x4A, 0x4A,           // LSR LSR LSR LSR
            0x8D, f001_lo, f001_hi,           // STA $F001
            0xA9, 0x07, 0x8D, f002_lo, f002_hi, // LDA #7 STA $F002    ; reload, acknowledge
            0x8D, f003_lo, f003_hi,           // STA $F003              ; acknowledge again
            0x98, 0x29, 0x07, 0x8D, 0x00, 0xA0, // TYA AND #7 STA $A000 ; PRG bank at $A000
            0x98, 0x8D, 0x00, 0xB0,           // TYA STA $B000          ; CHR bank
            0x8D, b001_lo, b001_hi,           // STA $B001
            0x29, 0x03,                       // AND #3
            0x8D, r9002_lo, r9002_hi,         // STA $9002              ; PRG-RAM, swap mode
            0x68, 0xAA, 0x68,                 // PLA TAX PLA
        ]);
        let rti = 0xE000 + code.len() as u16;
        code.push(0x40);
        let mut prg = vec![0xEA; 0x10000];
        let last = prg.len() - 0x2000;
        prg[last..last + code.len()].copy_from_slice(&code);
        let ([rti_lo, rti_hi], [irq_lo, irq_hi]) = (rti.to_le_bytes(), irq.to_le_bytes());
        let end = prg.len();
        prg[end - 6..].copy_from_slice(&[rti_lo, rti_hi, 0x00, 0xE0, irq_lo, irq_hi]);
        let cart = vrc4_cart(&prg, mapper, submapper, ram);
        let what = format!("VRC4 IRQ, mapper {mapper}.{submapper}");
        let s = lockstep(&cart, 6, |_| 0, &what);
        assert!(s.dispatches > 1000, "{s:?}");
        // The log saw every instruction boundary of the loop.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
        assert!(entries.len() >= 10, "{what}: {entries:02X?}");
    }
}

/// The VRC6's IRQ counter in cycle mode interrupts compiled code: the handler logs where each
/// IRQ came in and restarts the counter one cycle sooner each time, so the IRQs sweep over
/// every cycle of the main loop. The handler also switches PRG and CHR banks and turns PRG-RAM
/// on and off, which the loop reads and writes.
#[test]
fn vrc6_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    for mapper in [24u8, 26] {
        // Mapper 26 swaps A0 and A1 of the register addresses.
        let reg = |addr: u16| {
            let addr = if mapper == 26 { addr & !3 | (addr & 1) << 1 | (addr >> 1 & 1) } else { addr };
            addr.to_le_bytes()
        };
        let ([b003_lo, b003_hi], [f000_lo, f000_hi], [f001_lo, f001_hi]) = (reg(0xB003), reg(0xF000), reg(0xF001));
        let ([prg_lo, prg_hi], [chr_lo, chr_hi]) = (reg(0x8000), reg(0xD000));
        #[rustfmt::skip]
        let mut code = vec![
            0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
            0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
            0xA9, 0xA0, 0x8D, b003_lo, b003_hi, // LDA #$A0 STA $B003   ; PRG-RAM on
            0xA9, 0x00, 0x8D, f000_lo, f000_hi, // LDA #0 STA $F000     ; latch
            0xA9, 0x07, 0x8D, f001_lo, f001_hi, // LDA #7 STA $F001     ; cycle mode, enabled
            0xA0, 0x00, 0x58,                 // LDY #0 CLI
        ];
        let main = 0xE000 + code.len() as u16;
        let [main_lo, main_hi] = main.to_le_bytes();
        #[rustfmt::skip]
        code.extend([
            0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
            0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
            0x85, 0x12, 0xAD, 0x00, 0x80,     // STA $12 LDA $8000
            0x85, 0x13, 0xAD, 0x10, 0x68,     // STA $13 LDA $6810
            0x85, 0x14, 0x8D, 0x10, 0x68,     // STA $14 STA $6810
            0x4C, main_lo, main_hi,           // JMP main
        ]);
        let irq = 0xE000 + code.len() as u16;
        #[rustfmt::skip]
        code.extend([
            0x48, 0x8A, 0x48,                 // PHA TXA PHA
            0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
            0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
            0x98, 0x29, 0x3F,                 // TYA AND #$3F
            0x8D, f000_lo, f000_hi,           // STA $F000              ; 256 - Y & $3F cycles
            0xA9, 0x07, 0x8D, f001_lo, f001_hi, // LDA #7 STA $F001     ; reload, acknowledge
            0x98, 0x29, 0x07, 0x8D, prg_lo, prg_hi, // TYA AND #7 STA $8000 ; PRG bank
            0x98, 0x8D, chr_lo, chr_hi,       // TYA STA $D000          ; CHR bank
            0x29, 0x80, 0x09, 0x20,           // AND #$80 ORA #$20
            0x8D, b003_lo, b003_hi,           // STA $B003              ; PRG-RAM on and off
            0x68, 0xAA, 0x68,                 // PLA TAX PLA
        ]);
        let rti = 0xE000 + code.len() as u16;
        code.push(0x40);
        let mut prg = vec![0xEA; 0x10000];
        let last = prg.len() - 0x2000;
        prg[last..last + code.len()].copy_from_slice(&code);
        let ([rti_lo, rti_hi], [irq_lo, irq_hi]) = (rti.to_le_bytes(), irq.to_le_bytes());
        let end = prg.len();
        prg[end - 6..].copy_from_slice(&[rti_lo, rti_hi, 0x00, 0xE0, irq_lo, irq_hi]);
        let cart = vrc6_cart(&prg, mapper);
        let s = lockstep(&cart, 6, |_| 0, &format!("VRC6 IRQ, mapper {mapper}"));
        assert!(s.dispatches > 1000, "{s:?}");
        // The log saw every instruction boundary of the loop.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
        assert!(entries.len() >= 10, "mapper {mapper}: {entries:02X?}");
    }
}

/// The VRC7's IRQ counter in cycle mode interrupts compiled code: the handler logs where each
/// IRQ came in and restarts the counter one cycle sooner each time, so the IRQs sweep over
/// every cycle of the main loop. The handler also switches PRG and CHR banks and turns PRG-RAM
/// on and off, which the loop reads and writes.
#[test]
fn vrc7_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    for submapper in [1u8, 2] {
        // VRC7b takes A3 where VRC7a takes A4.
        let reg = |addr: u16| {
            let addr = if submapper == 1 && addr & 0x10 != 0 { addr & !0x10 | 0x08 } else { addr };
            addr.to_le_bytes()
        };
        let ([e010_lo, e010_hi], [f010_lo, f010_hi], [prg_lo, prg_hi]) = (reg(0xE010), reg(0xF010), reg(0x8010));
        #[rustfmt::skip]
        let mut code = vec![
            0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
            0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
            0xA9, 0x80, 0x8D, 0x00, 0xE0,     // LDA #$80 STA $E000     ; PRG-RAM on
            0xA9, 0x00, 0x8D, e010_lo, e010_hi, // LDA #0 STA $E010    ; latch
            0xA9, 0x07, 0x8D, 0x00, 0xF0,     // LDA #7 STA $F000       ; cycle mode, enabled
            0xA0, 0x00, 0x58,                 // LDY #0 CLI
        ];
        let main = 0xE000 + code.len() as u16;
        let [main_lo, main_hi] = main.to_le_bytes();
        #[rustfmt::skip]
        code.extend([
            0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
            0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
            0x85, 0x12, 0xAD, 0x00, 0xA0,     // STA $12 LDA $A000
            0x85, 0x13, 0xAD, 0x10, 0x68,     // STA $13 LDA $6810
            0x85, 0x14, 0x8D, 0x10, 0x68,     // STA $14 STA $6810
            0x4C, main_lo, main_hi,           // JMP main
        ]);
        let irq = 0xE000 + code.len() as u16;
        #[rustfmt::skip]
        code.extend([
            0x48, 0x8A, 0x48,                 // PHA TXA PHA
            0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
            0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
            0x98, 0x29, 0x3F,                 // TYA AND #$3F
            0x8D, e010_lo, e010_hi,           // STA $E010              ; 256 - Y & $3F cycles
            0xA9, 0x07, 0x8D, 0x00, 0xF0,     // LDA #7 STA $F000       ; reload, acknowledge
            0x8D, f010_lo, f010_hi,           // STA $F010              ; acknowledge again
            0x98, 0x29, 0x07, 0x8D, prg_lo, prg_hi, // TYA AND #7 STA $8010 ; PRG bank at $A000
            0x98, 0x8D, 0x00, 0xA0,           // TYA STA $A000          ; CHR bank
            0x29, 0x80,                       // AND #$80
            0x8D, 0x00, 0xE0,                 // STA $E000              ; PRG-RAM on and off
            0x68, 0xAA, 0x68,                 // PLA TAX PLA
        ]);
        let rti = 0xE000 + code.len() as u16;
        code.push(0x40);
        let mut prg = vec![0xEA; 0x10000];
        let last = prg.len() - 0x2000;
        prg[last..last + code.len()].copy_from_slice(&code);
        let ([rti_lo, rti_hi], [irq_lo, irq_hi]) = (rti.to_le_bytes(), irq.to_le_bytes());
        let end = prg.len();
        prg[end - 6..].copy_from_slice(&[rti_lo, rti_hi, 0x00, 0xE0, irq_lo, irq_hi]);
        let cart = vrc7_cart(&prg, submapper);
        let s = lockstep(&cart, 6, |_| 0, &format!("VRC7 IRQ, submapper {submapper}"));
        assert!(s.dispatches > 1000, "{s:?}");
        // The log saw every instruction boundary of the loop.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
        assert!(entries.len() >= 10, "submapper {submapper}: {entries:02X?}");
    }
}

/// The FME-7's IRQ counter interrupts compiled code running from a ROM bank at $6000: the
/// handler logs where each IRQ came in and restarts the counter one cycle sooner each time, so
/// the IRQs sweep over every cycle of the main loop. The handler also switches the CHR bank,
/// the PRG bank at $8000 and the one at $6000, between two banks with the same code but
/// different data, which the loop reads.
#[test]
fn fme7_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0xA9, 0x08, 0x8D, 0x00, 0x80,     // LDA #8 STA $8000
        0xA9, 0x02, 0x8D, 0x00, 0xA0,     // LDA #2 STA $A000       ; ROM bank 2 at $6000
        0xA9, 0x0F, 0x8D, 0x00, 0x80,     // LDA #$F STA $8000
        0xA9, 0x00, 0x8D, 0x00, 0xA0,     // LDA #0 STA $A000       ; counter high byte
        0xA9, 0x0D, 0x8D, 0x00, 0x80,     // LDA #$D STA $8000
        0xA9, 0x81, 0x8D, 0x00, 0xA0,     // LDA #$81 STA $A000     ; count, IRQ enabled
        0xA0, 0x00, 0x58,                 // LDY #0 CLI
        0x4C, 0x00, 0x60,                 // JMP $6000
    ];
    #[rustfmt::skip]
    let main = [
        0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
        0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
        0x85, 0x12, 0xAD, 0x00, 0x80,     // STA $12 LDA $8000
        0x85, 0x13, 0xAD, 0x00, 0x61,     // STA $13 LDA $6100
        0x85, 0x14, 0xAD, 0x00, 0xC0,     // STA $14 LDA $C000
        0x85, 0x15, 0x4C, 0x00, 0x60,     // STA $15 JMP $6000
    ];
    let irq = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,                 // PHA TXA PHA
        0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
        0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
        0xA9, 0x0E, 0x8D, 0x00, 0x80,     // LDA #$E STA $8000
        0x98, 0x29, 0x3F, 0x49, 0xFF,     // TYA AND #$3F EOR #$FF
        0x8D, 0x00, 0xA0,                 // STA $A000              ; 256 - Y & $3F cycles
        0xA9, 0x0F, 0x8D, 0x00, 0x80,     // LDA #$F STA $8000
        0xA9, 0x00, 0x8D, 0x00, 0xA0,     // LDA #0 STA $A000
        0xA9, 0x0D, 0x8D, 0x00, 0x80,     // LDA #$D STA $8000
        0xA9, 0x81, 0x8D, 0x00, 0xA0,     // LDA #$81 STA $A000     ; acknowledge
        0xA9, 0x09, 0x8D, 0x00, 0x80,     // LDA #9 STA $8000
        0x98, 0x29, 0x07, 0x8D, 0x00, 0xA0, // TYA AND #7 STA $A000 ; PRG bank at $8000
        0xA9, 0x08, 0x8D, 0x00, 0x80,     // LDA #8 STA $8000
        0x98, 0x29, 0x01, 0x09, 0x02,     // TYA AND #1 ORA #2
        0x8D, 0x00, 0xA0,                 // STA $A000              ; bank 2 or 3 at $6000
        0xA9, 0x00, 0x8D, 0x00, 0x80,     // LDA #0 STA $8000
        0x98, 0x8D, 0x00, 0xA0,           // TYA STA $A000          ; CHR bank
        0x68, 0xAA, 0x68,                 // PLA TAX PLA
    ]);
    let rti = 0xE000 + code.len() as u16;
    code.push(0x40);
    let mut prg = vec![0xEA; 0x10000];
    for bank in 0..8 {
        prg[bank * 0x2000] = bank as u8;
    }
    for bank in [2, 3] {
        prg[bank * 0x2000..][..main.len()].copy_from_slice(&main);
        prg[bank * 0x2000 + 0x100] = 0xB0 + bank as u8;
    }
    let last = prg.len() - 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let ([rti_lo, rti_hi], [irq_lo, irq_hi]) = (rti.to_le_bytes(), irq.to_le_bytes());
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[rti_lo, rti_hi, 0x00, 0xE0, irq_lo, irq_hi]);
    let cart = fme7_cart(&prg, false);
    let s = lockstep(&cart, 6, |_| 0, "FME-7 IRQ");
    assert!(s.dispatches > 1000, "{s:?}");
    // The log saw every instruction boundary of the loop, and the loop ran from both banks.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
    assert!(entries.len() >= 10, "{entries:02X?}");
    assert!(entries.iter().all(|&e| e < main.len() as u8), "{entries:02X?}");
}

/// The VRC3's IRQ counter interrupts compiled code running from the switchable bank at $8000:
/// the handler logs where each IRQ came in and gives the next period a different length each
/// time, so the IRQs sweep over the main loop. It alternates between the 16-bit and the 8-bit
/// mode, and switches the bank under the loop between two banks with the same code but
/// different data, which the loop reads.
#[test]
fn vrc3_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0xA9, 0x02, 0x8D, 0x00, 0xF0,     // LDA #2 STA $F000       ; bank 2 at $8000
        0xA9, 0x00, 0x8D, 0x00, 0x80,     // LDA #0 STA $8000
        0x8D, 0x00, 0x90,                 // STA $9000
        0xA9, 0x0F, 0x8D, 0x00, 0xA0,     // LDA #$F STA $A000
        0x8D, 0x00, 0xB0,                 // STA $B000              ; latch $FF00
        0xA9, 0x02, 0x8D, 0x00, 0xC0,     // LDA #2 STA $C000       ; reload, count
        0xA0, 0x00, 0x58,                 // LDY #0 CLI
        0x4C, 0x00, 0x80,                 // JMP $8000
    ];
    #[rustfmt::skip]
    let main = [
        0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
        0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
        0x85, 0x12, 0xAD, 0x00, 0x81,     // STA $12 LDA $8100
        0x85, 0x13, 0xAD, 0x00, 0xC0,     // STA $13 LDA $C000
        0x85, 0x14, 0x4C, 0x00, 0x80,     // STA $14 JMP $8000
    ];
    let irq = 0xC000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,                 // PHA TXA PHA
        0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
        0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
        0x98, 0x29, 0x3F,                 // TYA AND #$3F
        0x8D, 0x00, 0x80,                 // STA $8000
        0x4A, 0x4A, 0x4A, 0x4A,           // LSR LSR LSR LSR
        0x8D, 0x00, 0x90,                 // STA $9000              ; latch $FF00 + Y & $3F
        0x98, 0x29, 0x40, 0x4A, 0x4A,     // TYA AND #$40 LSR LSR
        0x4A, 0x4A, 0x09, 0x02,           // LSR LSR ORA #2
        0x8D, 0x00, 0xC0,                 // STA $C000              ; acknowledge, reload
        0x98, 0x29, 0x01, 0x09, 0x02,     // TYA AND #1 ORA #2
        0x8D, 0x00, 0xF0,                 // STA $F000              ; bank 2 or 3 at $8000
        0x68, 0xAA, 0x68,                 // PLA TAX PLA
    ]);
    let rti = 0xC000 + code.len() as u16;
    code.push(0x40);
    let mut prg = vec![0xEA; 0x20000];
    for bank in 0..8 {
        prg[bank * 0x4000] = bank as u8;
    }
    for bank in [2, 3] {
        prg[bank * 0x4000..][..main.len()].copy_from_slice(&main);
        prg[bank * 0x4000 + 0x100] = 0xB0 + bank as u8;
    }
    let last = prg.len() - 0x4000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let ([rti_lo, rti_hi], [irq_lo, irq_hi]) = (rti.to_le_bytes(), irq.to_le_bytes());
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[rti_lo, rti_hi, 0x00, 0xC0, irq_lo, irq_hi]);
    let cart = vrc3_cart(&prg, false);
    let s = lockstep(&cart, 6, |_| 0, "VRC3 IRQ");
    assert!(s.dispatches > 1000, "{s:?}");
    // The log saw many instruction boundaries of the loop, and only those.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
    assert!(entries.len() >= 10, "{entries:02X?}");
    assert!(entries.iter().all(|&e| e < main.len() as u8), "{entries:02X?}");
}

/// The H3001's IRQ counter interrupts compiled code running at $8000: the handler logs where
/// each IRQ came in and copies a reload value one cycle shorter each time into the running
/// counter, so the IRQs sweep over every cycle of the main loop. It also switches the bank of
/// register $8000 between two banks with the same code but different data, and the layout,
/// which puts the second-to-last bank (the same code again) under the loop and the switched
/// bank at $C000, which the loop reads.
#[test]
fn h3001_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0xA9, 0x02, 0x8D, 0x00, 0x80,     // LDA #2 STA $8000       ; bank 2 at $8000
        0xA9, 0x00, 0x8D, 0x06, 0x90,     // LDA #0 STA $9006
        0xA9, 0x01, 0x8D, 0x05, 0x90,     // LDA #1 STA $9005       ; reload $0100
        0x8D, 0x04, 0x90,                 // STA $9004              ; counter = reload
        0xA9, 0x80, 0x8D, 0x03, 0x90,     // LDA #$80 STA $9003     ; count
        0xA0, 0x00, 0x58,                 // LDY #0 CLI
        0x4C, 0x00, 0x80,                 // JMP $8000
    ];
    #[rustfmt::skip]
    let main = [
        0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
        0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
        0x85, 0x12, 0xAD, 0x00, 0x81,     // STA $12 LDA $8100
        0x85, 0x13, 0xAD, 0x00, 0xC1,     // STA $13 LDA $C100
        0x85, 0x14, 0xAD, 0x00, 0xA0,     // STA $14 LDA $A000
        0x85, 0x15, 0x4C, 0x00, 0x80,     // STA $15 JMP $8000
    ];
    let irq = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,                 // PHA TXA PHA
        0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
        0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
        0x98, 0x29, 0x3F, 0x49, 0xFF,     // TYA AND #$3F EOR #$FF
        0x8D, 0x06, 0x90,                 // STA $9006              ; 256 - Y & $3F cycles
        0xA9, 0x00, 0x8D, 0x05, 0x90,     // LDA #0 STA $9005
        0x8D, 0x04, 0x90,                 // STA $9004              ; acknowledge, reload
        0x98, 0x29, 0x01, 0x09, 0x02,     // TYA AND #1 ORA #2
        0x8D, 0x00, 0x80,                 // STA $8000              ; bank 2 or 3
        0x98, 0x0A, 0x0A, 0x0A,           // TYA ASL ASL ASL
        0x0A, 0x0A, 0x0A,                 // ASL ASL ASL
        0x8D, 0x00, 0x90,                 // STA $9000              ; layout from Y bit 1
        0x98, 0x8D, 0x00, 0xB0,           // TYA STA $B000          ; CHR bank
        0x68, 0xAA, 0x68,                 // PLA TAX PLA
    ]);
    let rti = 0xE000 + code.len() as u16;
    code.push(0x40);
    let mut prg = vec![0xEA; 0x20000];
    for bank in 0..16 {
        prg[bank * 0x2000] = bank as u8;
    }
    for bank in [2, 3, 14] {
        prg[bank * 0x2000..][..main.len()].copy_from_slice(&main);
        prg[bank * 0x2000 + 0x100] = 0xB0 + bank as u8;
    }
    let last = prg.len() - 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let ([rti_lo, rti_hi], [irq_lo, irq_hi]) = (rti.to_le_bytes(), irq.to_le_bytes());
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[rti_lo, rti_hi, 0x00, 0xE0, irq_lo, irq_hi]);
    let cart = h3001_cart(&prg, false);
    let s = lockstep(&cart, 6, |_| 0, "H3001 IRQ");
    assert!(s.dispatches > 1000, "{s:?}");
    // The log saw every instruction boundary of the loop, and only those; the loop read both
    // switched banks at $C000 in the swapped layout.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
    assert!(entries.len() >= 10, "{entries:02X?}");
    assert!(entries.iter().all(|&e| e < main.len() as u8), "{entries:02X?}");
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..30 {
        nes.run_frame();
        seen.insert((nes.bus.peek(0x13), nes.bus.peek(0x14)));
    }
    assert!(seen.contains(&(0xBE, 0xB2)) && seen.contains(&(0xBE, 0xB3)), "{seen:02X?}");
}

/// The Sunsoft-3's IRQ counter interrupts compiled code running at $8000: the handler
/// acknowledges, logs where each IRQ came in, writes a count one cycle shorter each time into
/// the stopped counter and starts it again, so the IRQs sweep over every cycle of the main
/// loop. It also switches the bank at $8000 between two banks with the same code but different
/// data, which the loop reads, and the CHR bank and the mirroring.
#[test]
fn sunsoft3_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0xA9, 0x02, 0x8D, 0x00, 0xF8,     // LDA #2 STA $F800       ; bank 2 at $8000
        0xA9, 0x01, 0x8D, 0x00, 0xC8,     // LDA #1 STA $C800       ; counter high byte
        0xA9, 0x00, 0x8D, 0x00, 0xC8,     // LDA #0 STA $C800       ; counter $0100
        0xA9, 0x10, 0x8D, 0x00, 0xD8,     // LDA #$10 STA $D800     ; count
        0xA0, 0x00, 0x58,                 // LDY #0 CLI
        0x4C, 0x00, 0x80,                 // JMP $8000
    ];
    #[rustfmt::skip]
    let main = [
        0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
        0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
        0x85, 0x12, 0xAD, 0x00, 0x81,     // STA $12 LDA $8100
        0x85, 0x13, 0xAD, 0x00, 0xA1,     // STA $13 LDA $A100
        0x85, 0x14, 0x4C, 0x00, 0x80,     // STA $14 JMP $8000
    ];
    let irq = 0xC000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,                 // PHA TXA PHA
        0x8D, 0x00, 0x80,                 // STA $8000              ; acknowledge
        0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
        0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
        0xA9, 0x00, 0x8D, 0x00, 0xC8,     // LDA #0 STA $C800       ; high byte
        0x98, 0x29, 0x3F, 0x49, 0xFF,     // TYA AND #$3F EOR #$FF
        0x8D, 0x00, 0xC8,                 // STA $C800              ; 256 - Y & $3F cycles
        0xA9, 0x10, 0x8D, 0x00, 0xD8,     // LDA #$10 STA $D800     ; count again
        0x98, 0x29, 0x01, 0x09, 0x02,     // TYA AND #1 ORA #2
        0x8D, 0x00, 0xF8,                 // STA $F800              ; bank 2 or 3
        0x98, 0x8D, 0x00, 0x88,           // TYA STA $8800          ; CHR bank
        0x8D, 0x00, 0xE8,                 // STA $E800              ; mirroring
        0x68, 0xAA, 0x68,                 // PLA TAX PLA
    ]);
    let rti = 0xC000 + code.len() as u16;
    code.push(0x40);
    let mut prg = vec![0xEA; 0x20000];
    for bank in 0..8 {
        prg[bank * 0x4000] = bank as u8;
    }
    for bank in [2, 3] {
        prg[bank * 0x4000..][..main.len()].copy_from_slice(&main);
        prg[bank * 0x4000 + 0x100] = 0xB0 + bank as u8;
        prg[bank * 0x4000 + 0x2100] = 0xC0 + bank as u8;
    }
    let last = prg.len() - 0x4000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let ([rti_lo, rti_hi], [irq_lo, irq_hi]) = (rti.to_le_bytes(), irq.to_le_bytes());
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[rti_lo, rti_hi, 0x00, 0xC0, irq_lo, irq_hi]);
    let cart = sunsoft3_cart(&prg, false);
    let s = lockstep(&cart, 6, |_| 0, "Sunsoft-3 IRQ");
    assert!(s.dispatches > 1000, "{s:?}");
    // The log saw every instruction boundary of the loop, and only those; the loop read both
    // switched banks.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
    assert!(entries.len() >= 10, "{entries:02X?}");
    assert!(entries.iter().all(|&e| e < main.len() as u8), "{entries:02X?}");
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..30 {
        nes.run_frame();
        seen.insert((nes.bus.peek(0x13), nes.bus.peek(0x14)));
    }
    assert!(seen.contains(&(0xB2, 0xC2)) && seen.contains(&(0xB3, 0xC3)), "{seen:02X?}");
}

/// The NES-EVENT's PRG lock, chip select and banks switched under running code: every 16 KiB
/// bank holds the same code at $C000, but for the bank number in one immediate operand. The
/// main loop resets the serial port, loads the control register (all four PRG modes), $E000
/// and $A000 from tables, and logs the bank number of the code that runs after each switch and
/// the bank at $8000; the NMI interrupts it anywhere, serial writes included.
#[test]
fn nes_event_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    let tables = 0xC100u16;
    let (ser_8000, ser_e000, ser_a000) = (0xC200u16, 0xC220u16, 0xC240u16);
    let call = |addr: u16| {
        let [lo, hi] = addr.to_le_bytes();
        [0x20, lo, hi]
    };
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A, // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40, // LDA #$40 STA $4017
        0xA9, 0x00,
    ];
    code.extend(call(ser_a000)); // $A000 = 0: arm the lock
    code.extend([0xA9, 0x10]);
    code.extend(call(ser_a000)); // $A000 = $10: unlocked
    code.extend([0xA9, 0x80, 0x8D, 0x00, 0x20, 0xA0, 0x00]); // NMI on; LDY #0
    let main = 0xC000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x80, 0x8D, 0x00, 0x80,     // LDA #$80 STA $8000     ; reset the serial port
        0x98, 0x29, 0x0F, 0xAA,           // TYA AND #$0F TAX
        0xBD, tables as u8, (tables >> 8) as u8, // LDA ctl,X
    ]);
    code.extend(call(ser_8000));
    code.extend([0xBD, (tables + 0x10) as u8, (tables >> 8) as u8]); // LDA e000,X
    code.extend(call(ser_e000));
    code.extend([0xBD, (tables + 0x20) as u8, (tables >> 8) as u8]); // LDA a000,X
    code.extend(call(ser_a000)); // returns into the code of the bank now at $C000
    let marker = code.len() + 1;
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x00,                       // LDA #bank (patched per bank)
        0x99, 0x00, 0x03,                 // STA $0300,Y
        0xAD, 0x00, 0xBF, 0x99, 0x00, 0x04, // LDA $BF00 STA $0400,Y ; the bank at $8000
        0xC8,                             // INY
        0x4C, main as u8, (main >> 8) as u8, // JMP main
    ]);
    let nmi = 0xC000 + code.len() as u16;
    code.extend([0xE6, 0x10, 0x40]); // INC $10 RTI
    let mut prg = vec![0xEA; 0x40000];
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        bank[..code.len()].copy_from_slice(&code);
        bank[marker] = b as u8;
        // Control: vertical mirroring in PRG modes 0-3; $E000 with PRG-RAM on; $A000: both
        // chips and every bank of the first, the timer held or running.
        for x in 0..16u8 {
            bank[0x100 + usize::from(x)] = 0x02 | (x & 3) << 2;
            bank[0x110 + usize::from(x)] = x.wrapping_mul(7) & 0x0F;
            bank[0x120 + usize::from(x)] =
                [0x10, 0x18, 0x02, 0x1C, 0x14, 0x0A, 0x16, 0x08][usize::from(x & 7)] ^ (x & 8) << 1;
        }
        bank[0x200..0x214].copy_from_slice(&mmc1_serial_routine(0x9FFF));
        bank[0x220..0x234].copy_from_slice(&mmc1_serial_routine(0xFFFF));
        bank[0x240..0x254].copy_from_slice(&mmc1_serial_routine(0xBFFF));
        bank[0x3F00] = 0xB0 + b as u8;
        let ([n0, n1], [r0, r1]) = (nmi.to_le_bytes(), 0xC000u16.to_le_bytes());
        bank[0x3FFA..].copy_from_slice(&[n0, n1, r0, r1, n0, n1]);
    }
    let cart = nes_event_cart(&prg);
    let s = lockstep(&cart, 30, |_| 0, "NES-EVENT switches");
    assert!(s.blocks_compiled > 0 && s.dispatches > 1000, "{s:?}");
    // The code of both chips ran after the switches.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    let ran: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
    assert!(ran.iter().any(|&b| b < 8) && ran.iter().any(|&b| b >= 8), "{ran:?}");
}

/// Move the NES-EVENT's counter `left` cycles short of its IRQ, as a save state could, and
/// have the console schedule the IRQ again.
fn nes_event_near_irq(nes: &mut Nes, left: u32) {
    use okfc_core::mapper::MapperSnapshot;
    use okfc_core::mapper::nes_event::IRQ_COUNT;
    let MapperSnapshot::NesEvent { mut state, chr_ram } = nes.bus.mapper.snapshot() else { panic!("not NES-EVENT") };
    state.counter = IRQ_COUNT - left;
    state.irq_synced = nes.cycles();
    nes.bus.mapper.restore(&MapperSnapshot::NesEvent { state, chr_ram }).unwrap();
    nes.bus.set_ppu_lockstep(false); // reschedules the board's IRQ
}

/// The NES-EVENT's timer interrupts compiled code running at $8000. Its IRQ comes over six
/// minutes after the timer starts: from a state in the main loop, the counter is put a little
/// shorter of it each time, so that the IRQs sweep over every cycle of the loop. The handler
/// logs where each came in, acknowledges, and starts the timer again in the other 32 KiB bank
/// of the first chip, which has the same loop but other data.
#[test]
fn nes_event_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    let ser_8000 = 0xC100u16;
    let ser_a000 = 0xC120u16;
    let call = |addr: u16| {
        let [lo, hi] = addr.to_le_bytes();
        [0x20, lo, hi]
    };
    let mut code = vec![0x78, 0xA2, 0xFF, 0x9A, 0xA9, 0x40, 0x8D, 0x17, 0x40, 0xA9, 0x00]; // ... LDA #0
    code.extend(call(ser_a000)); // arm the lock
    code.extend([0xA9, 0x10]);
    code.extend(call(ser_a000)); // unlocked
    code.extend([0xA9, 0x00]);
    code.extend(call(ser_8000)); // PRG mode 0: 32 KiB
    code.extend([0xA9, 0x00]);
    code.extend(call(ser_a000)); // bank 0, the timer running
    code.extend([0xA0, 0x00, 0x58, 0x4C, 0x00, 0x80]); // LDY #0 CLI JMP $8000
    let irq = 0xC000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,                 // PHA TXA PHA
        0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
        0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
        0xA9, 0x10,                       // LDA #$10
    ]);
    code.extend(call(ser_a000)); // acknowledge
    code.extend([0x98, 0x29, 0x01, 0x0A]); // TYA AND #1 ASL A
    code.extend(call(ser_a000)); // bank 0 or 1, running again
    code.extend([0x68, 0xAA, 0x68]); // PLA TAX PLA
    let rti = 0xC000 + code.len() as u16;
    code.push(0x40);
    #[rustfmt::skip]
    let main = [
        0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
        0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
        0x85, 0x12, 0xAD, 0x00, 0x81,     // STA $12 LDA $8100
        0x85, 0x13, 0x4C, 0x00, 0x80,     // STA $13 JMP $8000
    ];
    let mut prg = vec![0xEA; 0x40000];
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        if b % 2 == 0 {
            bank[..main.len()].copy_from_slice(&main);
            bank[0x100] = 0xB0 + b as u8;
        } else {
            bank[..code.len()].copy_from_slice(&code);
            bank[0x100..0x114].copy_from_slice(&mmc1_serial_routine(0x9FFF));
            bank[0x120..0x134].copy_from_slice(&mmc1_serial_routine(0xBFFF));
            let ([n0, n1], [i0, i1]) = (rti.to_le_bytes(), irq.to_le_bytes());
            bank[0x3FFA..].copy_from_slice(&[n0, n1, 0x00, 0xC0, i0, i1]);
        }
    }
    let cart = nes_event_cart(&prg);
    let mut reference = Nes::new(&cart).unwrap();
    for _ in 0..3 {
        reference.run_frame();
    }
    let base = reference.save_state();
    let mut nes = Nes::new(&cart).unwrap();
    let mut jit = Jit::new(CHAINED).unwrap();
    for k in 0..48 {
        reference.load_state(&base).unwrap();
        nes_event_near_irq(&mut reference, 2000 + k);
        nes.load_state(&reference.save_state()).unwrap();
        // As the emulator does after loading a state.
        jit.flush();
        reference.run_frame();
        jit.run_frame(&mut nes);
        assert!(reference.save_state() == nes.save_state(), "IRQ {k}: states differ");
        assert!(reference.frame_buffer() == nes.frame_buffer(), "IRQ {k}: pictures differ");
        assert_eq!(nes.bus.peek(0x0300), reference.bus.peek(0x0300), "IRQ {k}");
    }
    // Compiled code ran in every frame (the cache is flushed after each load).
    let s = jit.stats();
    assert!(s.blocks_compiled >= 48 && s.compiled_insns > 0 && s.dispatches > 240, "{s:?}");
    // The IRQs came in at every instruction boundary of the loop, and only there; the second
    // bank's data was read after the switch.
    let mut entries = std::collections::BTreeSet::new();
    for k in 0..48 {
        reference.load_state(&base).unwrap();
        nes_event_near_irq(&mut reference, 2000 + k);
        reference.run_frame();
        entries.insert(reference.bus.peek(0x0300));
        assert_eq!(reference.bus.peek(0x13), 0xB2, "IRQ {k}: the loop runs in the other bank");
    }
    assert!(entries.len() >= 8, "{entries:02X?}");
    assert!(entries.iter().all(|&e| e < main.len() as u8), "{entries:02X?}");
}

/// The SS88006's IRQ counter interrupts compiled code running at $8000: the handler logs where
/// each IRQ came in and copies a reload value one cycle shorter each time into the running
/// counter, so the IRQs sweep over every cycle of the main loop. It also switches the bank at
/// $8000 between two banks with the same code but different data, the bank at $C000, which the
/// loop reads, and the PRG-RAM's write protection, under a loop that writes to it.
#[test]
fn ss88006_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0xA9, 0x02, 0x8D, 0x00, 0x80,     // LDA #2 STA $8000       ; bank 2 at $8000
        0xA9, 0x03, 0x8D, 0x02, 0x90,     // LDA #3 STA $9002       ; PRG-RAM read/write
        0xA9, 0x00, 0x8D, 0x00, 0xE0,     // LDA #0 STA $E000
        0x8D, 0x01, 0xE0, 0x8D, 0x03, 0xE0, // STA $E001 STA $E003
        0xA9, 0x01, 0x8D, 0x02, 0xE0,     // LDA #1 STA $E002       ; reload $0100
        0x8D, 0x00, 0xF0,                 // STA $F000              ; counter = reload
        0x8D, 0x01, 0xF0,                 // STA $F001              ; count, 16 bits
        0xA0, 0x00, 0x58,                 // LDY #0 CLI
        0x4C, 0x00, 0x80,                 // JMP $8000
    ];
    #[rustfmt::skip]
    let main = [
        0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
        0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
        0x85, 0x12, 0xAD, 0x00, 0x81,     // STA $12 LDA $8100
        0x85, 0x13, 0xAD, 0x00, 0xC1,     // STA $13 LDA $C100
        0x85, 0x14, 0xEE, 0x00, 0x61,     // STA $14 INC $6100
        0xAD, 0x00, 0x61, 0x85, 0x15,     // LDA $6100 STA $15
        0x4C, 0x00, 0x80,                 // JMP $8000
    ];
    let irq = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,                 // PHA TXA PHA
        0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
        0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
        0x98, 0x29, 0x3F, 0x49, 0xFF,     // TYA AND #$3F EOR #$FF
        0x8D, 0x00, 0xE0,                 // STA $E000
        0x4A, 0x4A, 0x4A, 0x4A,           // LSR LSR LSR LSR
        0x8D, 0x01, 0xE0,                 // STA $E001              ; 255 - Y & $3F
        0xA9, 0x00, 0x8D, 0x02, 0xE0,     // LDA #0 STA $E002
        0x8D, 0x00, 0xF0,                 // STA $F000              ; acknowledge, reload
        0x98, 0x29, 0x01, 0x09, 0x02,     // TYA AND #1 ORA #2
        0x8D, 0x00, 0x80,                 // STA $8000              ; bank 2 or 3
        0x98, 0x4A, 0x29, 0x01, 0x09, 0x04, // TYA LSR AND #1 ORA #4
        0x8D, 0x00, 0x90,                 // STA $9000              ; bank 4 or 5 at $C000
        0x98, 0x4A, 0x4A, 0x09, 0x01,     // TYA LSR LSR ORA #1
        0x8D, 0x02, 0x90,                 // STA $9002              ; writes from Y bit 3
        0x98, 0x8D, 0x00, 0xA0,           // TYA STA $A000          ; CHR bank, low bits
        0x68, 0xAA, 0x68,                 // PLA TAX PLA
    ]);
    let rti = 0xE000 + code.len() as u16;
    code.push(0x40);
    let mut prg = vec![0xEA; 0x20000];
    for bank in 0..16 {
        prg[bank * 0x2000] = bank as u8;
    }
    for bank in [2, 3] {
        prg[bank * 0x2000..][..main.len()].copy_from_slice(&main);
    }
    for bank in 2..6 {
        prg[bank * 0x2000 + 0x100] = 0xB0 + bank as u8;
    }
    let last = prg.len() - 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let ([rti_lo, rti_hi], [irq_lo, irq_hi]) = (rti.to_le_bytes(), irq.to_le_bytes());
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[rti_lo, rti_hi, 0x00, 0xE0, irq_lo, irq_hi]);
    let cart = ss88006_cart(&prg, true);
    let s = lockstep(&cart, 6, |_| 0, "SS88006 IRQ");
    assert!(s.dispatches > 1000, "{s:?}");
    // The log saw every instruction boundary of the loop, and only those; the loop read both
    // banks at $8000 and both at $C000.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
    assert!(entries.len() >= 10, "{entries:02X?}");
    assert!(entries.iter().all(|&e| e < main.len() as u8), "{entries:02X?}");
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..30 {
        nes.run_frame();
        seen.insert((nes.bus.peek(0x13), nes.bus.peek(0x14)));
    }
    for want in [0xB2, 0xB3] {
        assert!(seen.iter().any(|&(at_8000, _)| at_8000 == want), "{seen:02X?}");
    }
    for want in [0xB4, 0xB5] {
        assert!(seen.iter().any(|&(_, at_c000)| at_c000 == want), "{seen:02X?}");
    }
}

/// Mapper 78 switches the bank at $8000 together with the CHR bank and the mirroring: each
/// bank has its own code at $8000 (counting where it runs) that switches its own bank through
/// a fastmem store (`STA ($F0),Y`) and then through a static store, and the NMI handler
/// switches under whatever code it interrupted. The background is on, so the CHR and
/// mirroring switches show. The board always has bus conflicts.
#[test]
fn irem74161_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 8;
    let mut prg = vec![0xEA; BANKS * 0x4000];
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // 8000 INC $0300+b
            0x98, 0x18, 0x69, 0x1D, 0xA8, // 8003 TYA CLC ADC #$1D TAY
            0xB1, 0xF0, // 8008 LDA ($F0),Y
            0x91, 0xF0, // 800A STA ($F0),Y        ; latch Y: CHR, mirroring and PRG bank
            0xEE, 0x10 + b, 0x03, // 800C INC $0310+b (in the new bank)
            0xA9, 0x1A, 0x8D, 0x1A, 0xFE, // 800F LDA #$1A / STA $FE1A ; PRG bank 2
            0xEE, 0x20 + b, 0x03, // 8014 INC $0320+b (bank 2's code)
            0x4C, 0x00, 0x80, // 8017 JMP $8000
        ];
        bank[..own.len()].copy_from_slice(&own);
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0, // LDA #$00 / STA $F0
        0xA9, 0xFE, 0x85, 0xF1, // LDA #$FE / STA $F1   ; ($F0) -> table at $FE00
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // CIRAM page 1 full of tile $FF, which latch bit 3 shows at $2400 on both boards (page 0
    // holds tile 0), so that the mirroring switches show too.
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x08, 0x8D, 0x08, 0xFE, // LDA #$08 / STA $FE08
        0xA9, 0x24, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2400
        0xA9, 0xFF, 0xA2, 0x00, 0xA0, 0x04, // LDA #$FF LDX #0 LDY #4
        0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA, // STA $2007 INX BNE
        0x88, 0xD0, 0xF7, // DEY BNE
        0xA9, 0x00, 0x8D, 0x00, 0xFE, // LDA #$00 / STA $FE00
        0xA9, 0x80, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20, // scroll X 128 (left half $2000) ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0x80, // JMP $8000
    ]);
    let nmi = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xA9, 0x45, 0x8D, 0x45, 0xFE, // LDA #$45 / STA $FE45 ; PRG bank 5, CHR bank 4
        0x68, // PLA
    ]);
    let rti = 0xE000 + code.len() as u16;
    code.push(0x40);
    let fixed = (BANKS - 1) * 0x4000;
    prg[fixed + 0x2000..][..code.len()].copy_from_slice(&code);
    for n in 0..=0xFFu8 {
        prg[fixed + 0x3E00 + usize::from(n)] = n;
    }
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    prg[fixed + 0x3FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE0, rti_lo, rti_hi]);
    for submapper in [3, 1] {
        let cart = irem74161_cart(&prg, submapper);
        // The program does what it says: after the first round, the loop starts in bank 2 or
        // (after an NMI) bank 5, and every bank was switched to.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
        assert_eq!((counts[0], counts[1]), (1, 0), "loop starts: {counts:?}");
        assert!((0..BANKS as u16).all(|b| nes.bus.peek(0x0310 + b) != 0), "switch targets");
        assert!(nes.bus.peek(0x0400) >= 2, "NMIs");

        let s = lockstep(&cart, 120, |_| 0, &format!("mapper 78 submapper {submapper} switches under running code"));
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
    }
}

/// Mapper 97 switches the bank at $C000 together with the mirroring, through its register in
/// the fixed bank at $8000-$BFFF: each bank has its own code at $C000 (counting where it runs)
/// that switches its own bank through a fastmem store (`STA ($F0),Y`) and then through a static
/// store, and the NMI handler switches under whatever code it interrupted. The vectors are in
/// the switchable bank, so every bank ends with them. The background is on, so the mirroring
/// switches show.
#[test]
fn tam_s1_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 8;
    let mut prg = vec![0xEA; BANKS * 0x4000];
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // C000 INC $0300+b
            0x98, 0x18, 0x69, 0x1D, 0xA8, // C003 TYA CLC ADC #$1D TAY
            0xB1, 0xF0, // C008 LDA ($F0),Y
            0x91, 0xF0, // C00A STA ($F0),Y        ; register Y: mirroring and PRG bank
            0xEE, 0x10 + b, 0x03, // C00C INC $0310+b (in the new bank)
            0xA9, 0x82, 0x8D, 0x82, 0xBE, // C00F LDA #$82 / STA $BE82 ; PRG bank 2, vertical
            0xEE, 0x20 + b, 0x03, // C014 INC $0320+b (bank 2's code)
            0x4C, 0x00, 0xC0, // C017 JMP $C000
        ];
        bank[..own.len()].copy_from_slice(&own);
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0, // LDA #$00 / STA $F0
        0xA9, 0xBE, 0x85, 0xF1, // LDA #$BE / STA $F1   ; ($F0) -> table at $BE00
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // CIRAM page 1 full of tile $FF, which vertical mirroring shows at $2400 (page 0 holds
    // tile 0), so that the mirroring switches show.
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x80, 0x8D, 0x80, 0xBE, // LDA #$80 / STA $BE80 ; vertical
        0xA9, 0x24, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2400
        0xA9, 0xFF, 0xA2, 0x00, 0xA0, 0x04, // LDA #$FF LDX #0 LDY #4
        0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA, // STA $2007 INX BNE
        0x88, 0xD0, 0xF7, // DEY BNE
        0xA9, 0x00, 0x8D, 0x00, 0xBE, // LDA #$00 / STA $BE00 ; horizontal, bank 0
        0xA9, 0x80, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20, // scroll X 128 (left half $2000) ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0xC0, // JMP $C000
    ]);
    let nmi = 0xA000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xA9, 0x45, 0x8D, 0x45, 0xBE, // LDA #$45 / STA $BE45 ; PRG bank 5, horizontal
        0x68, // PLA
    ]);
    let rti = 0xA000 + code.len() as u16;
    code.push(0x40);
    let fixed = (BANKS - 1) * 0x4000;
    prg[fixed + 0x2000..][..code.len()].copy_from_slice(&code);
    for n in 0..=0xFFu8 {
        prg[fixed + 0x3E00 + usize::from(n)] = n;
    }
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    for bank in prg.chunks_mut(0x4000) {
        bank[0x3FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xA0, rti_lo, rti_hi]);
    }
    let cart = tam_s1_cart(&prg);
    // The program does what it says: after the first round, the loop starts in bank 2 or
    // (after an NMI) bank 5, and every bank was switched to.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
    assert_eq!((counts[0], counts[1]), (1, 0), "loop starts: {counts:?}");
    assert!((0..BANKS as u16).all(|b| nes.bus.peek(0x0310 + b) != 0), "switch targets");
    assert!(nes.bus.peek(0x0400) >= 2, "NMIs");

    let s = lockstep(&cart, 120, |_| 0, "mapper 97 switches under running code");
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
}

/// The TC0190 (mapper 33) switches the bank at $8000 together with the mirroring: each bank
/// has its own code at $8000 (counting where it runs) that switches its own bank through a
/// fastmem store (`STA ($F0),Y`) and then through a static store to a mirror of the
/// register, and the NMI handler switches $8000, $A000 and CHR banks under whatever code it
/// interrupted. The background is on, so the CHR and mirroring switches show.
#[test]
fn tc0190_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 16;
    let mut prg = vec![0xEA; BANKS * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // 8000 INC $0300+b
            0xA5, 0x10, 0x18, 0x69, 0x05, // 8003 LDA $10 CLC ADC #$05
            0x29, 0x4F, 0x85, 0x10, // 8008 AND #$4F STA $10  ; bank 0-15, mirroring bit
            0x91, 0xF0, // 800C STA ($F0),Y        ; switch $8000
            0xEE, 0x10 + b, 0x03, // 800E INC $0310+b (in the new bank)
            0xA9, 0x02, 0x8D, 0x04, 0x90, // 8011 LDA #$02 / STA $9004 ; PRG bank 2
            0xEE, 0x20 + b, 0x03, // 8016 INC $0320+b (bank 2's code)
            0xAD, 0x00, 0xA0, 0x85, 0x12, // 8019 LDA $A000 / STA $12
            0x4C, 0x00, 0x80, // 801E JMP $8000
        ];
        bank[..own.len()].copy_from_slice(&own);
        bank[0x40] = b;
    }
    // In the last bank, after its own code: $E000 shows it, but it only runs at $8000.
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0, 0x85, 0x10, // LDA #$00 / STA $F0 / STA $10
        0xA9, 0x80, 0x85, 0xF1, // LDA #$80 / STA $F1   ; ($F0) -> $8000
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // CIRAM page 1 full of tile $FF, which vertical mirroring shows at $2400 (page 0 holds
    // tile 0), so that the mirroring switches show too.
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x24, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2400
        0xA9, 0xFF, 0xA2, 0x00, 0xA0, 0x04, // LDA #$FF LDX #0 LDY #4
        0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA, // STA $2007 INX BNE
        0x88, 0xD0, 0xF7, // DEY BNE
        0xA9, 0x80, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20, // scroll X 128 (left half $2000) ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0x80, // JMP $8000
    ]);
    let nmi = 0xE100 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xAD, 0x00, 0x04, 0x29, 0x0F, // LDA $0400 / AND #$0F
        0x8D, 0x01, 0x80, // STA $8001            ; bank at $A000
        0x8D, 0x02, 0x80, 0x8D, 0x00, 0xA0, // STA $8002 / STA $A000 ; CHR banks
        0xA9, 0x45, 0x8D, 0x00, 0x80, // LDA #$45 / STA $8000 ; PRG bank 5, horizontal
        0x68, // PLA
    ]);
    let rti = 0xE100 + code.len() as u16;
    code.push(0x40);
    let fixed = (BANKS - 1) * 0x2000;
    prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    prg[fixed + 0x1FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE1, rti_lo, rti_hi]);
    let cart = tc0190_cart(&prg, 33);
    // The program does what it says: after the first round, the loop starts in bank 2 or
    // (after an NMI) bank 5, and every bank was switched to.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
    assert_eq!((counts[0], counts[1]), (1, 0), "loop starts: {counts:?}");
    assert!((0..BANKS as u16).all(|b| nes.bus.peek(0x0310 + b) != 0), "switch targets");
    assert!(nes.bus.peek(0x0400) >= 2, "NMIs");

    let s = lockstep(&cart, 120, |_| 0, "mapper 33 switches under running code");
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
}

/// The TC0690's scanline IRQ, which asserts some dots after the A12 rise that raises it,
/// interrupts compiled code running at $8000 while the PPU renders (sprites at $1000 clock the
/// counter on every line): the handler logs where each IRQ came in, reloads the counter with a
/// latch that changes every time, and switches the bank under the loop between two banks with
/// the same code but different data, and a CHR bank.
#[test]
fn tc0690_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // BIT $2002 BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // BIT $2002 BPL
        0xA9, 0x02, 0x8D, 0x00, 0x80,     // LDA #2 STA $8000       ; bank 2 at $8000
        0xA9, 0xFA, 0x8D, 0x00, 0xC0,     // LDA #$FA STA $C000     ; latch 5
        0x8D, 0x01, 0xC0, 0x8D, 0x02, 0xC0, // STA $C001 STA $C002  ; reload, enable
        0xA9, 0x88, 0x8D, 0x00, 0x20,     // LDA #$88 STA $2000     ; NMI, sprites at $1000
        0xA9, 0x1E, 0x8D, 0x01, 0x20,     // LDA #$1E STA $2001     ; rendering on
        0xA0, 0x00, 0x58,                 // LDY #0 CLI
        0x4C, 0x00, 0x80,                 // JMP $8000
    ];
    #[rustfmt::skip]
    let main = [
        0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
        0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
        0x85, 0x12, 0xAD, 0x00, 0x81,     // STA $12 LDA $8100
        0x85, 0x13, 0xAD, 0x00, 0xC0,     // STA $13 LDA $C000
        0x85, 0x14, 0x4C, 0x00, 0x80,     // STA $14 JMP $8000
    ];
    let irq = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,                 // PHA TXA PHA
        0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
        0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
        0x8D, 0x03, 0xC0,                 // STA $C003              ; acknowledge
        0x98, 0x29, 0x07, 0x49, 0xFF,     // TYA AND #7 EOR #$FF
        0x8D, 0x00, 0xC0,                 // STA $C000              ; latch Y & 7
        0x8D, 0x01, 0xC0, 0x8D, 0x02, 0xC0, // STA $C001 STA $C002  ; reload, enable
        0x98, 0x29, 0x01, 0x09, 0x02,     // TYA AND #1 ORA #2
        0x8D, 0x00, 0x80,                 // STA $8000              ; bank 2 or 3 at $8000
        0x98, 0x8D, 0x00, 0xA0,           // TYA STA $A000          ; CHR bank at $1000
        0x68, 0xAA, 0x68,                 // PLA TAX PLA
    ]);
    code.push(0x40); // RTI
    let nmi = 0xE000 + code.len() as u16;
    code.extend([0x8D, 0x01, 0xC0, 0x40]); // STA $C001 RTI      ; reload every frame
    let mut prg = vec![0xEA; 0x20000];
    for bank in 0..16 {
        prg[bank * 0x2000] = bank as u8;
    }
    for bank in [2, 3] {
        prg[bank * 0x2000..][..main.len()].copy_from_slice(&main);
        prg[bank * 0x2000 + 0x100] = 0xB0 + bank as u8;
    }
    let last = prg.len() - 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let ([nmi_lo, nmi_hi], [irq_lo, irq_hi]) = (nmi.to_le_bytes(), irq.to_le_bytes());
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE0, irq_lo, irq_hi]);
    let cart = tc0190_cart(&prg, 48);
    let s = lockstep(&cart, 6, |_| 0, "TC0690 IRQ");
    assert!(s.dispatches > 300, "{s:?}");
    // The log saw many instruction boundaries of the loop, and only those; the loop read both
    // switched banks.
    let mut nes = Nes::new(&cart).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..6 {
        nes.run_frame();
        seen.insert(nes.bus.peek(0x13));
    }
    let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
    assert!(entries.len() >= 10, "{entries:02X?}");
    assert!(entries.iter().all(|&e| e < main.len() as u8), "{entries:02X?}");
    assert!(seen.contains(&0xB2) && seen.contains(&0xB3), "{seen:02X?}");
}

/// The MC-ACC's scanline IRQ, raised at a fall of A12 that its prescaler lets through,
/// interrupts compiled code running at $8000 while the PPU renders (sprites at $1000): the
/// handler logs where each IRQ came in, reloads the counter with a latch that changes every
/// time (restarting the prescaler), and switches the bank under the loop between two banks
/// with the same code but different data, and a CHR bank.
#[test]
fn mc_acc_irq_interrupts_compiled_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // BIT $2002 BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // BIT $2002 BPL
        0xA2, 0x06, 0x8E, 0x00, 0x80,     // LDX #6 STX $8000
        0xA9, 0x02, 0x8D, 0x01, 0x80,     // LDA #2 STA $8001       ; bank 2 at $8000
        0xA9, 0x05, 0x8D, 0x00, 0xC0,     // LDA #5 STA $C000       ; latch 5
        0x8D, 0x01, 0xC0, 0x8D, 0x01, 0xE0, // STA $C001 STA $E001  ; reload, enable
        0xA9, 0x88, 0x8D, 0x00, 0x20,     // LDA #$88 STA $2000     ; NMI, sprites at $1000
        0xA9, 0x1E, 0x8D, 0x01, 0x20,     // LDA #$1E STA $2001     ; rendering on
        0xA0, 0x00, 0x58,                 // LDY #0 CLI
        0x4C, 0x00, 0x80,                 // JMP $8000
    ];
    #[rustfmt::skip]
    let main = [
        0xE6, 0x10, 0xA5, 0x10, 0x65, 0x11, // INC $10 LDA $10 ADC $11
        0x85, 0x11, 0x45, 0x10, 0x0A,     // STA $11 EOR $10 ASL A
        0x85, 0x12, 0xAD, 0x00, 0x81,     // STA $12 LDA $8100
        0x85, 0x13, 0xAD, 0x00, 0xC0,     // STA $13 LDA $C000
        0x85, 0x14, 0x4C, 0x00, 0x80,     // STA $14 JMP $8000
    ];
    let irq = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0x8A, 0x48,                 // PHA TXA PHA
        0xBA, 0xBD, 0x04, 0x01,           // TSX LDA $0104,X        ; return address low
        0x99, 0x00, 0x03, 0xC8,           // STA $0300,Y INY
        0x8D, 0x00, 0xE0,                 // STA $E000              ; acknowledge
        0x98, 0x29, 0x07,                 // TYA AND #7
        0x8D, 0x00, 0xC0,                 // STA $C000              ; latch Y & 7
        0x8D, 0x01, 0xC0, 0x8D, 0x01, 0xE0, // STA $C001 STA $E001  ; reload, enable
        0xA2, 0x06, 0x8E, 0x00, 0x80,     // LDX #6 STX $8000
        0x98, 0x29, 0x01, 0x09, 0x02,     // TYA AND #1 ORA #2
        0x8D, 0x01, 0x80,                 // STA $8001              ; bank 2 or 3 at $8000
        0xA2, 0x02, 0x8E, 0x00, 0x80,     // LDX #2 STX $8000
        0x8C, 0x01, 0x80,                 // STY $8001              ; CHR bank at $1000
        0x68, 0xAA, 0x68,                 // PLA TAX PLA
    ]);
    code.push(0x40); // RTI
    let nmi = 0xE000 + code.len() as u16;
    code.extend([0x8D, 0x01, 0xC0, 0x40]); // STA $C001 RTI      ; reload every frame
    let mut prg = vec![0xEA; 0x20000];
    for bank in 0..16 {
        prg[bank * 0x2000] = bank as u8;
    }
    for bank in [2, 3] {
        prg[bank * 0x2000..][..main.len()].copy_from_slice(&main);
        prg[bank * 0x2000 + 0x100] = 0xB0 + bank as u8;
    }
    let last = prg.len() - 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let ([nmi_lo, nmi_hi], [irq_lo, irq_hi]) = (nmi.to_le_bytes(), irq.to_le_bytes());
    let end = prg.len();
    prg[end - 6..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE0, irq_lo, irq_hi]);
    let cart = mc_acc_cart(&prg);
    let s = lockstep(&cart, 6, |_| 0, "MC-ACC IRQ");
    assert!(s.dispatches > 300, "{s:?}");
    // The log saw many instruction boundaries of the loop, and only those; the loop read both
    // switched banks.
    let mut nes = Nes::new(&cart).unwrap();
    assert_eq!(nes.bus.mapper.name(), "MC-ACC");
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..6 {
        nes.run_frame();
        seen.insert(nes.bus.peek(0x13));
    }
    let entries: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
    assert!(entries.len() >= 10, "{entries:02X?}");
    assert!(entries.iter().all(|&e| e < main.len() as u8), "{entries:02X?}");
    assert!(seen.contains(&0xB2) && seen.contains(&0xB3), "{seen:02X?}");
}

/// The Sunsoft-4 of Nantettatte!! Baseball under compiled code. The main loop, in the fixed
/// bank, switches the internal bank at $8000 through a fastmem store (`STA ($F0),Y`) and
/// calls the bank's routine (which counts where it runs), then shows the option ROM and reads
/// it through a fastmem read (`LDA ($F2),Y`), a static read of its signature (counting hits
/// and misses), and an indexed read whose dummy read lands in it, and writes PRG-RAM. The NMI
/// handler restarts the licensing timer every 8th frame, so that the option ROM answers in
/// about half of them, and switches the CHR banks, the nametable banks and the nametable mode
/// (CHR-ROM or CIRAM, every mirroring) while the background is on.
#[test]
fn sunsoft4_switches_and_the_option_rom_under_compiled_code() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x20000];
    for b in 0..8 {
        // $8000: the bank number; $8001: INC $0300+b, RTS.
        prg[b * 0x4000..][..5].copy_from_slice(&[b as u8, 0xEE, b as u8, 0x03, 0x60]);
    }
    #[rustfmt::skip]
    let main = [
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // E000 SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0, 0x85, 0xF2, 0x85, 0x10, // LDA #0 STA $F0 STA $F2 STA $10
        0xA9, 0xF0, 0x85, 0xF1, 0xA9, 0x80, 0x85, 0xF3, // ($F0) -> $F000, ($F2) -> $8000
        0x2C, 0x02, 0x20, 0x10, 0xFB, 0x2C, 0x02, 0x20, 0x10, 0xFB, // two vblanks
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
        0xA9, 0x16, 0x8D, 0x07, 0x20, 0xA9, 0x2A, 0x8D, 0x07, 0x20, // two colors
        0xA9, 0x80, 0x8D, 0x00, 0x20, 0xA9, 0x0A, 0x8D, 0x01, 0x20, // NMI on, background on
        0xA0, 0x00, // LDY #0
        // E03F: main loop.
        0xA5, 0x10, 0x18, 0x69, 0x03, 0x29, 0x07, 0x09, 0x18, 0x85, 0x10, // next internal bank, RAM on
        0x91, 0xF0, // STA ($F0),Y         ; switch $8000
        0x20, 0x01, 0x80, // JSR $8001
        0xA9, 0x03, 0x8D, 0x00, 0xF0, // LDA #$03 STA $F000 ; option ROM, RAM off
        0xB1, 0xF2, 0x85, 0x20, // LDA ($F2),Y STA $20
        0xAD, 0xF8, 0xBF, 0xC9, 0x53, 0xD0, 0x04, // LDA $BFF8 CMP #'S' BNE miss
        0xE6, 0x30, 0xD0, 0x02, // INC $30 BNE over (hits)
        0xE6, 0x31, // miss: INC $31
        0xA2, 0x20, 0xBD, 0xF0, 0xBF, 0x85, 0x22, // LDX #$20 LDA $BFF0,X STA $22 ; dummy $BF10
        0xC8, // INY
        0xA9, 0x18, 0x8D, 0x00, 0xF0, 0xEE, 0x00, 0x60, // RAM on, INC $6000
        0x4C, 0x3F, 0xE0, // JMP $E03F
    ];
    assert_eq!(main[0x3F..0x41], [0xA5, 0x10]);
    let nmi = 0xE000 + main.len() as u16;
    #[rustfmt::skip]
    let handler = [
        0x48, 0x8A, 0x48, // PHA TXA PHA
        0xEE, 0x00, 0x04, 0xAD, 0x00, 0x04, 0x29, 0x07, 0xD0, 0x08, // INC $0400, every 8th:
        0xA9, 0x03, 0x8D, 0x00, 0xF0, 0x8D, 0x00, 0x60, // option ROM, RAM off, STA $6000
        0xAD, 0x00, 0x04, 0x8D, 0x00, 0x80, 0x8D, 0x00, 0xC0, // CHR bank 0, nametable bank 0
        0x49, 0x55, 0x8D, 0x00, 0xD0, 0x8D, 0x00, 0x90, // nametable bank 1, CHR bank 1
        0x29, 0x13, 0x8D, 0x00, 0xE0, // nametable mode and mirroring
        0xA5, 0x10, 0x8D, 0x00, 0xF0, // the main loop's bank back
        0x68, 0xAA, 0x68, 0x40, // PLA TAX PLA RTI
    ];
    let fixed = 7 * 0x4000 + 0x2000;
    prg[fixed..][..main.len()].copy_from_slice(&main);
    prg[fixed + main.len()..][..handler.len()].copy_from_slice(&handler);
    let [lo, hi] = nmi.to_le_bytes();
    prg[0x1FFFA..].copy_from_slice(&[lo, hi, 0x00, 0xE0, lo, hi]);
    let mut option: Vec<u8> = (0..0x4000u32).map(|i| (i * 13 + (i >> 3)) as u8 | 0x80).collect();
    option[0x3FF8] = b'S';
    prg.extend(option);
    let cart = sunsoft4_cart(&prg, 1);

    // The program does what it says: every bank ran, and the signature read both hit and
    // missed.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..30 {
        nes.run_frame();
    }
    assert!((0..8).all(|b| nes.bus.peek(0x0300 + b) != 0), "banks");
    let (hits, misses) = (nes.bus.peek(0x30), nes.bus.peek(0x31));
    assert!(hits != 0 && misses != 0, "signature hits {hits}, misses {misses}");

    let s = lockstep(&cart, 30, |_| 0, "mapper 68 switches and option ROM under running code");
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
}

/// Namco 108 bank switches under compiled code: a loop at $8000, the same in every bank but
/// for the bank numbers it counts with, selects R6 and switches its own bank through
/// `STA ($F0),Y` (a fastmem write that faults into the register), then switches to bank 2
/// with a plain store; the NMI handler switches $A000 and CHR banks (R4 for the background's
/// tile 0 on mapper 76, whose R2 is at $0000), mapper 154's page (bit 1 of its count, written
/// to $E000, where the other boards have no register), mapper 95's page of $2000 and $2400
/// with R0 (bit 5 of the count; the fill of $2400 went to page 0 there), and leaves R6
/// selected, with bank 5, under whatever code it interrupted. The background is on, so the CHR
/// and page switches show.
#[test]
fn namco108_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 16;
    let mut prg = vec![0xEA; BANKS * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // 8000 INC $0300+b
            0xA9, 0x06, 0x8D, 0x00, 0x80, // 8003 LDA #$06 STA $8000 ; select R6
            0xA5, 0x10, 0x18, 0x69, 0x05, // 8008 LDA $10 CLC ADC #$05
            0x29, 0x0F, 0x85, 0x10, // 800D AND #$0F STA $10  ; bank 0-15
            0x91, 0xF0, // 8011 STA ($F0),Y        ; switch $8000
            0xEE, 0x10 + b, 0x03, // 8013 INC $0310+b (in the new bank)
            0xA9, 0x02, 0x8D, 0x01, 0x80, // 8016 LDA #$02 STA $8001 ; PRG bank 2
            0xEE, 0x20 + b, 0x03, // 801B INC $0320+b (bank 2's code)
            0xAD, 0x00, 0xA0, 0x85, 0x12, // 801E LDA $A000 STA $12
            0x4C, 0x00, 0x80, // 8023 JMP $8000
        ];
        bank[..own.len()].copy_from_slice(&own);
        bank[0x40] = b;
    }
    // In the last bank, after its own code: $E000 shows it, but it only runs at $8000.
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x01, 0x85, 0xF0, 0xA9, 0x00, 0x85, 0x10, // LDA #$01 STA $F0 LDA #$00 STA $10
        0xA9, 0x80, 0x85, 0xF1, // LDA #$80 / STA $F1   ; ($F0) -> $8001
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // CIRAM page 1 full of tile $FF at $2400, page 0 of tile 0, and the background from the
    // 1 KiB banks at $1000.
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x24, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2400
        0xA9, 0xFF, 0xA2, 0x00, 0xA0, 0x04, // LDA #$FF LDX #0 LDY #4
        0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA, // STA $2007 INX BNE
        0x88, 0xD0, 0xF7, // DEY BNE
        0xA9, 0x80, 0x8D, 0x05, 0x20, // scroll X 128 (left half $2000)
        0xA9, 0x90, 0x8D, 0x00, 0x20, // NMI on, background at $1000
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0x80, // JMP $8000
    ]);
    let nmi = 0xE100 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xA9, 0x07, 0x8D, 0x00, 0x80, 0xAD, 0x00, 0x04, 0x8D, 0x01, 0x80, // R7 = count
        0xA9, 0x00, 0x8D, 0x00, 0x80, 0xAD, 0x00, 0x04, 0x8D, 0x01, 0x80, // R0 = count
        0xA9, 0x02, 0x8D, 0x00, 0x80, 0xAD, 0x00, 0x04, 0x8D, 0x01, 0x80, // R2 = count
        0xA9, 0x04, 0x8D, 0x00, 0x80, 0xAD, 0x00, 0x04, 0x8D, 0x01, 0x80, // R4 = count
        0xAD, 0x00, 0x04, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x8D, 0x00, 0xE0, // page = count bit 1
        0xA9, 0x06, 0x8D, 0x00, 0x80, 0xA9, 0x05, 0x8D, 0x01, 0x80, // R6 = 5, left selected
        0x68, // PLA
    ]);
    let rti = 0xE100 + code.len() as u16;
    code.push(0x40);
    let fixed = (BANKS - 1) * 0x2000;
    prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    prg[fixed + 0x1FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE1, rti_lo, rti_hi]);
    for mapper in [206, 88, 154, 76, 95] {
        let cart = namco108_cart(&prg, mapper);
        // The program does what it says: after the first round, the loop starts in bank 2 or
        // (after an NMI) bank 5, and every bank was switched to.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
        assert_eq!((counts[0], counts[1]), (1, 0), "mapper {mapper}: loop starts: {counts:?}");
        assert!((0..BANKS as u16).all(|b| nes.bus.peek(0x0310 + b) != 0), "mapper {mapper}: switch targets");
        assert!(nes.bus.peek(0x0400) >= 2, "mapper {mapper}: NMIs");

        let what = format!("mapper {mapper} switches under running code");
        let s = lockstep(&cart, 120, |_| 0, &what);
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
    }
}

/// Mapper 210 bank switches under compiled code: each bank has its own code at $8000 (counting
/// where it runs) that switches its own bank through a fastmem store to $E000 (`STA ($F0),Y`,
/// with the 340's mirroring bits going round) and then through a static store to a mirror of
/// that register; the NMI handler switches $A000, CHR banks and the 175's PRG-RAM enable, and
/// leaves bank 5 with horizontal mirroring under whatever code it interrupted. The background
/// is on, so the CHR and mirroring switches show.
#[test]
fn namco175_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 16;
    let mut prg = vec![0xEA; BANKS * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // 8000 INC $0300+b
            0xA5, 0x10, 0x18, 0x69, 0x45, // 8003 LDA $10 CLC ADC #$45
            0x29, 0xCF, 0x85, 0x10, // 8008 AND #$CF STA $10  ; bank 0-15, mirroring bits
            0x91, 0xF0, // 800C STA ($F0),Y        ; switch $8000
            0xEE, 0x10 + b, 0x03, // 800E INC $0310+b (in the new bank)
            0xA9, 0x02, 0x8D, 0xFF, 0xE7, // 8011 LDA #$02 / STA $E7FF ; PRG bank 2
            0xEE, 0x20 + b, 0x03, // 8016 INC $0320+b (bank 2's code)
            0xAD, 0x00, 0xA0, 0x85, 0x12, // 8019 LDA $A000 / STA $12 ; $EE, the INC above
            0xEE, 0x00, 0x60, // 801E INC $6000 (PRG-RAM, writable or read-only; open bus on the 340)
            0x8D, 0x01, 0x60, // 8021 STA $6001
            0x4C, 0x00, 0x80, // 8024 JMP $8000
        ];
        bank[..own.len()].copy_from_slice(&own);
        bank[0x40] = b;
    }
    // In the last bank, after its own code: $E000 shows it, but it only runs at $8000.
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0, 0x85, 0x10, // LDA #$00 / STA $F0 / STA $10
        0xA9, 0xE0, 0x85, 0xF1, // LDA #$E0 / STA $F1   ; ($F0) -> $E000
        0xA9, 0x40, 0x8D, 0x00, 0xE0, // LDA #$40 / STA $E000 ; bank 0, vertical on the 340
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // CIRAM page 1 full of tile $FF, which vertical mirroring shows at $2400 (page 0 holds
    // tile 0), so that the mirroring switches show too.
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x24, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2400
        0xA9, 0xFF, 0xA2, 0x00, 0xA0, 0x04, // LDA #$FF LDX #0 LDY #4
        0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA, // STA $2007 INX BNE
        0x88, 0xD0, 0xF7, // DEY BNE
        0xA9, 0x80, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20, // scroll X 128 (left half $2000) ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0x80, // JMP $8000
    ]);
    let nmi = 0xE100 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xAD, 0x00, 0x04, 0x29, 0x0F, // LDA $0400 / AND #$0F
        0x8D, 0x00, 0xE8, // STA $E800            ; bank at $A000
        0x8D, 0x00, 0x80, 0x8D, 0x00, 0xA0, // STA $8000 / STA $A000 ; CHR banks
        0x8D, 0x00, 0xC0, // STA $C000            ; the 175's PRG-RAM enable (bit 0)
        0xA9, 0xC5, 0x8D, 0x00, 0xE0, // LDA #$C5 / STA $E000 ; PRG bank 5, horizontal
        0x68, // PLA
    ]);
    let rti = 0xE100 + code.len() as u16;
    code.push(0x40);
    let fixed = (BANKS - 1) * 0x2000;
    prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    prg[fixed + 0x1FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE1, rti_lo, rti_hi]);
    for submapper in [2, 1] {
        let cart = namco175_cart(&prg, submapper);
        // The program does what it says: after the first round, the loop starts in bank 2 or
        // (after an NMI) bank 5, and every bank was switched to.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
        assert_eq!((counts[0], counts[1]), (1, 0), "submapper {submapper}: loop starts: {counts:?}");
        assert!((0..BANKS as u16).all(|b| nes.bus.peek(0x0310 + b) != 0), "submapper {submapper}: switch targets");
        assert!(nes.bus.peek(0x0400) >= 2, "submapper {submapper}: NMIs");
        if submapper == 1 {
            assert_eq!(nes.bus.peek(0x6001), 0xEE, "the loop stores to PRG-RAM while it is enabled");
        }

        let what = format!("mapper 210 submapper {submapper} switches under running code");
        let s = lockstep(&cart, 120, |_| 0, &what);
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
    }
}

/// Mapper 87 latch writes from compiled code ([`latch_writes_from_compiled_code`]).
#[test]
fn j87_latch_writes_from_compiled_code() {
    if !Jit::supported() {
        return;
    }
    latch_writes_from_compiled_code(j87_cart, "mapper 87 latch writes");
}

/// Mapper 184 latch writes from compiled code ([`latch_writes_from_compiled_code`]): the values
/// switch both 4 KiB banks.
#[test]
fn sunsoft1_latch_writes_from_compiled_code() {
    if !Jit::supported() {
        return;
    }
    latch_writes_from_compiled_code(sunsoft1_cart, "mapper 184 latch writes");
}

/// Writes to a CHR bank latch at $6000-$7FFF from compiled code, on the 32 KiB cartridge that
/// `cart` builds around the program, while the background renders: a static store to $6000, a
/// read-modify-write of $7FFF (open bus, then two writes), a fastmem store through a pointer
/// into $6000-$601F (`STA ($F0),Y`), and stores from the NMI handler under whatever code it
/// interrupted. None of them may be lost or reach the PPU early.
fn latch_writes_from_compiled_code(cart: fn(&[u8]) -> Cartridge, what: &str) {
    let mut prg = vec![0xEA; 0x8000];
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0, // LDA #$00 / STA $F0
        0xA9, 0x60, 0x85, 0xF1, // LDA #$60 / STA $F1   ; ($F0) -> $6000
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA0, 0x04, 0xA2, 0x00, // LDY #4 LDX #0
        0x8A, 0x8D, 0x07, 0x20, // TXA STA $2007       ; tiles and attributes
        0xE8, 0xD0, 0xF9, // INX BNE
        0x88, 0xD0, 0xF6, // DEY BNE
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x80, 0x8D, 0x00, 0x20, // LDA #$80 / STA $2000 ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
    ]);
    let main = 0x8000 + code.len() as u16;
    let [main_lo, main_hi] = main.to_le_bytes();
    #[rustfmt::skip]
    code.extend([
        0xEE, 0x00, 0x03, // INC $0300            ; rounds of the loop
        0x8A, 0x8D, 0x00, 0x60, // TXA / STA $6000    ; static store
        0xEE, 0xFF, 0x7F, // INC $7FFF            ; read-modify-write
        0x29, 0x1F, 0xA8, 0x4A, // AND #$1F TAY LSR A
        0x91, 0xF0, // STA ($F0),Y         ; fastmem store
        0xE8, // INX
        0x4C, main_lo, main_hi, // JMP main
    ]);
    let nmi = 0x8000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xAD, 0x00, 0x04, 0x8D, 0x23, 0x71, // LDA $0400 / STA $7123
        0x68, // PLA
        0x40, // RTI
    ]);
    prg[..code.len()].copy_from_slice(&code);
    let [nmi_lo, nmi_hi] = nmi.to_le_bytes();
    prg[0x7FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0x80, nmi_lo, nmi_hi]);
    let cart = cart(&prg);
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    assert!(nes.bus.peek(0x0300) != 0 && nes.bus.peek(0x0400) >= 2, "{what}: the loop and the NMI ran");
    let s = lockstep(&cart, 120, |_| 0, what);
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
}

/// G-101 bank switches and PRG-mode flips under running compiled code. The loop switches the
/// bank it runs from at $8000 through a fastmem store, then sets PRG mode 1, which replaces it
/// with the second-to-last bank and moves the switched bank to $C000, where the loop goes on and
/// switches the bank it runs from once more, before mode 0 replaces it with the second-to-last
/// bank. The mode writes flip the mirroring too. The NMI handler switches $A000 and calls the
/// bank there, and switches CHR banks. On Major League's board (submapper 1) the mode writes do
/// nothing, so the same code takes other paths.
#[test]
fn g101_switches_and_mode_flips_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 16;
    let mut prg = vec![0xEA; BANKS * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // 00 INC $0300+b        ; at $8000, mode 0
            0xA5, 0x10, 0x18, 0x69, 0x05, // 03 LDA $10 CLC ADC #$05
            0x29, 0x0F, 0x85, 0x10, // 08 AND #$0F STA $10
            0x91, 0xF0, // 0C STA ($F0),Y        ; switch $8000
            0xEE, 0x10 + b, 0x03, // 0E INC $0310+b (in the new bank)
            0xA9, 0x02, 0x8D, 0xFF, 0x9F, // 11 LDA #$02 STA $9FFF ; mode 1, vertical
            0xEE, 0x20 + b, 0x03, // 16 INC $0320+b (the second-to-last bank's)
            0x4C, 0x1C, 0xC0, // 19 JMP $C01C
            0xEE, 0x30 + b, 0x03, // 1C INC $0330+b        ; at $C000: the register's bank
            0xA5, 0x10, 0x18, 0x69, 0x04, // 1F LDA $10 CLC ADC #$04
            0x29, 0x0F, 0x85, 0x10, // 24 AND #$0F STA $10
            0x8D, 0x00, 0x80, // 28 STA $8000           ; switch $C000 (mode 1)
            0xEE, 0x40 + b, 0x03, // 2B INC $0340+b (in the new bank)
            0xA9, 0x01, 0x8D, 0x00, 0x90, // 2E LDA #$01 STA $9000 ; mode 0, horizontal
            0xEE, 0x50 + b, 0x03, // 33 INC $0350+b (the second-to-last bank's)
            0xEE, 0x00, 0x60, // 36 INC $6000 (PRG-RAM, or open bus)
            0x4C, 0x00, 0x80, // 39 JMP $8000
            0xEA, 0xEA, 0xEA, 0xEA, // 3C
            0xEE, 0x60 + b, 0x03, 0x60, // 40 INC $0360+b RTS  ; called at $A040
        ];
        bank[..own.len()].copy_from_slice(&own);
    }
    // In the last bank, after its own code: $E000 shows it, but it only runs at $8000.
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0, 0x85, 0x10, 0xA8, // LDA #$00 / STA $F0 / STA $10 / TAY
        0xA9, 0x80, 0x85, 0xF1, // LDA #$80 / STA $F1   ; ($F0) -> $8000
        0xA9, 0x01, 0x8D, 0x00, 0x90, // LDA #$01 / STA $9000 ; mode 0, horizontal
        0xA9, 0x00, 0x8D, 0x00, 0x80, // LDA #$00 / STA $8000 ; bank 0
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // CIRAM page 1 full of tile $FF (page 0 holds tile 0), which vertical mirroring shows at
    // $2400, so that the mirroring switches show too.
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x28, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2800 (page 1)
        0xA9, 0xFF, 0xA2, 0x00, 0xA0, 0x04, // LDA #$FF LDX #0 LDY #4
        0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA, // STA $2007 INX BNE
        0x88, 0xD0, 0xF7, // DEY BNE
        0xA9, 0x80, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20, // scroll X 128 (left half $2000) ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0x80, // JMP $8000
    ]);
    let nmi = 0xE100 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xAD, 0x00, 0x04, 0x29, 0x0F, // LDA $0400 / AND #$0F
        0x8D, 0xFF, 0xAF, // STA $AFFF            ; bank at $A000
        0x8D, 0xF0, 0xBF, 0x8D, 0xF5, 0xBF, // STA $BFF0 / STA $BFF5 ; CHR banks
        0x20, 0x40, 0xA0, // JSR $A040            ; its INC $0360+b
        0x68, // PLA
    ]);
    let rti = 0xE100 + code.len() as u16;
    code.push(0x40);
    let fixed = (BANKS - 1) * 0x2000;
    prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    prg[fixed + 0x1FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE1, rti_lo, rti_hi]);
    for (submapper, ram) in [(0, false), (0, true), (1, false)] {
        let cart = g101_cart(&prg, submapper, ram);
        let what = format!("mapper 32 submapper {submapper} (PRG-RAM {ram}) switches under running code");
        // The program does what it says: the banks whose counters it increments.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let ran =
            |base: u16| -> Vec<u8> { (0..BANKS as u8).filter(|&b| nes.bus.peek(base + u16::from(b)) != 0).collect() };
        let all: Vec<u8> = (0..BANKS as u8).collect();
        assert_eq!(ran(0x0300), all, "{what}: rounds of the loop start in every bank");
        assert_eq!(ran(0x0310), all, "{what}: $8000 switched to every bank");
        if submapper == 0 {
            assert_eq!(ran(0x0320), [14], "{what}: mode 1 shows the second-to-last bank at $8000");
            assert_eq!(ran(0x0330), all, "{what}: and the register's bank at $C000");
            assert_eq!(ran(0x0340), all, "{what}: $C000 switched to every bank");
            assert_eq!(ran(0x0350), [14], "{what}: mode 0 shows the second-to-last bank at $C000");
        } else {
            assert_eq!(ran(0x0320), all, "{what}: $9FFF left the bank at $8000 alone");
            for base in [0x0330, 0x0340, 0x0350] {
                assert_eq!(ran(base), [14], "{what}: $C000 kept the second-to-last bank (${base:04X})");
            }
        }
        assert!(nes.bus.peek(0x0400) >= 2 && ran(0x0360).len() >= 2, "{what}: NMIs and their calls to $A040");
        if ram {
            assert!(nes.bus.peek(0x6000) != 0, "{what}: the loop counts in PRG-RAM");
        }

        let s = lockstep(&cart, 120, |_| 0, &what);
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
    }
}

/// X1-005 bank switches under running compiled code. The loop switches the bank it runs from at
/// $8000 through a store to $7EFA from compiled code, shows the new bank at $C000 too and goes
/// on there, where it switches the bank it runs from once more, through $7EFF, the mirror of
/// $7EFE, and counts in the chip's RAM through its mirror at $7F80. The NMI handler switches
/// $A000 and calls the bank there, switches CHR banks and flips the mirroring, on mapper 207
/// through bit 7 of $7EF0. With the RAM left disabled, its count goes nowhere.
#[test]
fn x1005_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 16;
    let mut prg = vec![0xEA; BANKS * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // 00 INC $0300+b        ; at $8000
            0xA5, 0x10, 0x18, 0x69, 0x05, // 03 LDA $10 CLC ADC #$05
            0x29, 0x0F, 0x85, 0x10, // 08 AND #$0F STA $10
            0x91, 0xF0, // 0C STA ($F0),Y        ; switch $8000 ($7EFA)
            0xEE, 0x10 + b, 0x03, // 0E INC $0310+b (in the new bank)
            0x8D, 0xFE, 0x7E, // 11 STA $7EFE           ; the same bank at $C000
            0x4C, 0x17, 0xC0, // 14 JMP $C017
            0xEE, 0x20 + b, 0x03, // 17 INC $0320+b        ; at $C000
            0xA5, 0x10, 0x18, 0x69, 0x04, // 1A LDA $10 CLC ADC #$04
            0x29, 0x0F, 0x85, 0x10, // 1F AND #$0F STA $10
            0x8D, 0xFF, 0x7E, // 23 STA $7EFF           ; switch $C000
            0xEE, 0x30 + b, 0x03, // 26 INC $0330+b (in the new bank)
            0xEE, 0x80, 0x7F, // 29 INC $7F80           ; the chip's RAM, if enabled
            0x4C, 0x00, 0x80, // 2C JMP $8000
            0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, // 2F
            0xEE, 0x40 + b, 0x03, 0x60, // 3C INC $0340+b RTS  ; called at $A03C
        ];
        bank[..own.len()].copy_from_slice(&own);
    }
    // In the last bank, after its own code: $E000 shows it, but it only runs at $8000 and $C000.
    let program = |enable_ram: bool| {
        #[rustfmt::skip]
        let mut code = vec![
            0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
            0xA9, 0xFA, 0x85, 0xF0, 0xA9, 0x7E, 0x85, 0xF1, // ($F0) -> $7EFA
            0xA9, 0x00, 0x85, 0x10, 0xA8, // LDA #$00 / STA $10 / TAY
            0x8D, 0xFA, 0x7E, // STA $7EFA            ; bank 0 at $8000
            0xA9, if enable_ram { 0xA3 } else { 0xA2 }, 0x8D, 0xF8, 0x7E, // the RAM enable
            0xA9, 0x80, 0x8D, 0xF1, 0x7E, // LDA #$80 / STA $7EF1 ; $2800 on page 1 (mapper 207)
            0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
            0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
            0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
        ];
        for color in [0x0F, 0x16, 0x2A, 0x30] {
            code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
        }
        // CIRAM page 1 full of tile $FF (page 0 holds tile 0), which vertical mirroring, or bit 7
        // of $7EF0 on mapper 207, shows at $2400, so that the mirroring switches show too.
        #[rustfmt::skip]
        code.extend([
            0xA9, 0x28, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2800 (page 1)
            0xA9, 0xFF, 0xA2, 0x00, 0xA0, 0x04, // LDA #$FF LDX #0 LDY #4
            0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA, // STA $2007 INX BNE
            0x88, 0xD0, 0xF7, // DEY BNE
            0xA9, 0x80, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20, // scroll X 128 (left half $2000) ; NMI on
            0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
            0xA0, 0x00, // LDY #$00
            0x4C, 0x00, 0x80, // JMP $8000
        ]);
        let nmi = 0xE100 + code.len() as u16;
        #[rustfmt::skip]
        code.extend([
            0x48, // PHA
            0xEE, 0x00, 0x04, // INC $0400
            0xAD, 0x00, 0x04, 0x29, 0x0F, // LDA $0400 / AND #$0F
            0x8D, 0xFD, 0x7E, // STA $7EFD            ; bank at $A000
            0x8D, 0xF2, 0x7E, 0x8D, 0x75, 0x7E, // STA $7EF2 / STA $7E75 ; CHR banks
            0x8D, 0xF6, 0x7E, // STA $7EF6            ; mirroring (mapper 80)
            0x4A, 0x6A, 0x8D, 0xF0, 0x7E, // LSR A / ROR A / STA $7EF0 ; bit 0 to bit 7 (mapper 207)
            0x20, 0x3C, 0xA0, // JSR $A03C            ; its INC $0340+b
            0x68, // PLA
        ]);
        let rti = 0xE100 + code.len() as u16;
        code.push(0x40);
        let mut prg = prg.clone();
        let fixed = (BANKS - 1) * 0x2000;
        prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
        let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
        prg[fixed + 0x1FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE1, rti_lo, rti_hi]);
        prg
    };
    for (mapper, enable_ram) in [(80, true), (80, false), (207, true)] {
        let cart = x1005_cart(&program(enable_ram), mapper, mapper == 80);
        let what = format!("mapper {mapper} (RAM enabled {enable_ram}) switches under running code");
        // The program does what it says: the banks whose counters it increments.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let ran =
            |base: u16| -> Vec<u8> { (0..BANKS as u8).filter(|&b| nes.bus.peek(base + u16::from(b)) != 0).collect() };
        let all: Vec<u8> = (0..BANKS as u8).collect();
        assert_eq!(ran(0x0300), all, "{what}: rounds of the loop start in every bank");
        assert_eq!(ran(0x0310), all, "{what}: $8000 switched to every bank");
        assert_eq!(ran(0x0320), all, "{what}: $C000 showed every bank");
        assert_eq!(ran(0x0330), all, "{what}: $C000 switched to every bank");
        assert!(nes.bus.peek(0x0400) >= 2 && ran(0x0340).len() >= 2, "{what}: NMIs and their calls to $A03C");
        let okfc_core::mapper::Mapper::X1005(board) = &nes.bus.mapper else { panic!("{what}: not an X1-005 board") };
        assert_eq!(board.state().ram[0] != 0, enable_ram, "{what}: the loop counts in the RAM");

        let s = lockstep(&cart, 120, |_| 0, &what);
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
    }
}

/// X1-017 bank switches under running compiled code, on mapper 82 and on the same program in
/// mapper 552's bank order. The loop switches the bank it runs from at $8000 through a store to
/// $7EFA from compiled code (bank `n` is the value `n << 2` on mapper 82), shows the new bank at
/// $C000 too and goes on there, where it switches the bank it runs from once more, and counts
/// in each part of the chip's RAM. The NMI handler switches $A000 and calls the bank there,
/// switches CHR banks and flips the mirroring and the CHR inversion. With the RAM left
/// disabled, its counts go nowhere.
#[test]
fn x1017_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 16;
    let mut prg = vec![0xEA; BANKS * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // 00 INC $0300+b        ; at $8000
            0xA5, 0x10, 0x18, 0x69, 0x14, // 03 LDA $10 CLC ADC #$14 ; 5 banks on
            0x29, 0x3C, 0x85, 0x10, // 08 AND #$3C STA $10
            0x91, 0xF0, // 0C STA ($F0),Y        ; switch $8000 ($7EFA)
            0xEE, 0x10 + b, 0x03, // 0E INC $0310+b (in the new bank)
            0x8D, 0xFC, 0x7E, // 11 STA $7EFC           ; the same bank at $C000
            0x4C, 0x17, 0xC0, // 14 JMP $C017
            0xEE, 0x20 + b, 0x03, // 17 INC $0320+b        ; at $C000
            0xA5, 0x10, 0x18, 0x69, 0x10, // 1A LDA $10 CLC ADC #$10 ; 4 banks on
            0x29, 0x3C, 0x85, 0x10, // 1F AND #$3C STA $10
            0x8D, 0xFC, 0x7E, // 23 STA $7EFC           ; switch $C000
            0xEE, 0x30 + b, 0x03, // 26 INC $0330+b (in the new bank)
            0xEE, 0x00, 0x64, 0xEE, 0x00, 0x6C, 0xEE, 0x00, 0x73, // 29 INC $6400 $6C00 $7300 ; the RAM
            0x4C, 0x00, 0x80, // 32 JMP $8000
            0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, // 35
            0xEE, 0x40 + b, 0x03, 0x60, // 3C INC $0340+b RTS  ; called at $A03C
        ];
        bank[..own.len()].copy_from_slice(&own);
    }
    // In the last bank, after its own code: $E000 shows it, but it only runs at $8000 and $C000.
    let program = |enable_ram: bool| {
        // The keys, or values one off.
        let keys = [0xCA, 0x69, 0x84].map(|k: u8| if enable_ram { k } else { k ^ 1 });
        #[rustfmt::skip]
        let mut code = vec![
            0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
            0xA9, 0xFA, 0x85, 0xF0, 0xA9, 0x7E, 0x85, 0xF1, // ($F0) -> $7EFA
            0xA9, 0x00, 0x85, 0x10, 0xA8, // LDA #$00 / STA $10 / TAY
            0x8D, 0xFA, 0x7E, // STA $7EFA            ; bank 0 at $8000
            0xA9, keys[0], 0x8D, 0xF7, 0x7E, // the RAM enables
            0xA9, keys[1], 0x8D, 0xF8, 0x7E,
            0xA9, keys[2], 0x8D, 0xF9, 0x7E,
            0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
            0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
            0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
        ];
        for color in [0x0F, 0x16, 0x2A, 0x30] {
            code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
        }
        // CIRAM page 1 full of tile $FF (page 0 holds tile 0), which vertical mirroring shows at
        // $2400, so that the mirroring switches show too.
        #[rustfmt::skip]
        code.extend([
            0xA9, 0x28, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2800 (page 1)
            0xA9, 0xFF, 0xA2, 0x00, 0xA0, 0x04, // LDA #$FF LDX #0 LDY #4
            0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA, // STA $2007 INX BNE
            0x88, 0xD0, 0xF7, // DEY BNE
            0xA9, 0x80, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20, // scroll X 128 (left half $2000) ; NMI on
            0xA9, 0x1A, 0x8D, 0x01, 0x20, // LDA #$1A / STA $2001 ; background and sprites on
            0xA0, 0x00, // LDY #$00
            0x4C, 0x00, 0x80, // JMP $8000
        ]);
        let nmi = 0xE100 + code.len() as u16;
        #[rustfmt::skip]
        code.extend([
            0x48, // PHA
            0xEE, 0x00, 0x04, // INC $0400
            0xAD, 0x00, 0x04, 0x29, 0x0F, // LDA $0400 / AND #$0F
            0x0A, 0x0A, 0x8D, 0xFB, 0x7E, // ASL A / ASL A / STA $7EFB ; bank at $A000
            0x8D, 0xF2, 0x7E, 0x8D, 0xF1, 0x7E, // STA $7EF2 / STA $7EF1 ; CHR banks
            0x4A, 0x4A, 0x8D, 0xF6, 0x7E, // LSR A / LSR A / STA $7EF6 ; mirroring and inversion
            0x20, 0x3C, 0xA0, // JSR $A03C            ; its INC $0340+b
            0x68, // PLA
        ]);
        let rti = 0xE100 + code.len() as u16;
        code.push(0x40);
        let mut prg = prg.clone();
        let fixed = (BANKS - 1) * 0x2000;
        prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
        let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
        prg[fixed + 0x1FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE1, rti_lo, rti_hi]);
        prg
    };
    for (mapper, enable_ram) in [(82, true), (82, false), (552, true)] {
        let prg = if mapper == 82 { program(enable_ram) } else { x1017_rom_order(&program(enable_ram)) };
        let cart = x1017_cart(&prg, mapper);
        let what = format!("mapper {mapper} (RAM enabled {enable_ram}) switches under running code");
        // The program does what it says: the banks whose counters it increments.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let ran =
            |base: u16| -> Vec<u8> { (0..BANKS as u8).filter(|&b| nes.bus.peek(base + u16::from(b)) != 0).collect() };
        let all: Vec<u8> = (0..BANKS as u8).collect();
        assert_eq!(ran(0x0300), all, "{what}: rounds of the loop start in every bank");
        assert_eq!(ran(0x0310), all, "{what}: $8000 switched to every bank");
        assert_eq!(ran(0x0320), all, "{what}: $C000 showed every bank");
        assert_eq!(ran(0x0330), all, "{what}: $C000 switched to every bank");
        assert!(nes.bus.peek(0x0400) >= 2 && ran(0x0340).len() >= 2, "{what}: NMIs and their calls to $A03C");
        let okfc_core::mapper::Mapper::X1017(board) = &nes.bus.mapper else { panic!("{what}: not an X1-017 board") };
        let ram = &board.state().ram;
        let counted = [0x400, 0xC00, 0x1300].map(|at| ram[at] != 0);
        assert_eq!(counted, [enable_ram; 3], "{what}: the loop counts in each part of the RAM");

        let s = lockstep(&cart, 120, |_| 0, &what);
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
    }
}

/// The MMC6's RAM, which the arena shows read-only while the CPU can read a half of it (a
/// view the board fills): compiled code reads and writes it through static and indexed
/// addresses, its mirrors and across the boundary of its halves, while the NMI handler switches
/// its enables ($A001) and the enable of the whole ($8000 bit 5) under whatever code it
/// interrupted. Reads find the view, a view with a half of zeros or nothing (the board's open
/// bus), and writes fault and go to the board.
#[test]
fn mmc6_ram_under_compiled_code() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let main = [
        0x78, 0xD8, 0xA2, 0xFF, 0x9A,     // E000 SEI CLD LDX #$FF TXS
        0xA9, 0x20, 0x8D, 0x00, 0x80,     // E005 LDA #$20 STA $8000 ; RAM enabled
        0xA9, 0xF0, 0x8D, 0x01, 0xA0,     // E00A LDA #$F0 STA $A001 ; both halves read/write
        0xA9, 0x00, 0x85, 0xF0, 0xA9, 0x72, 0x85, 0xF1, // E00F ($F0) -> $7200
        0xA9, 0x00, 0x85, 0xF2, 0xA9, 0x7E, 0x85, 0xF3, // E017 ($F2) -> $7E00, a mirror of $7200
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // E01F BIT $2002 BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // E024 BIT $2002 BPL
        0xA9, 0x80, 0x8D, 0x00, 0x20,     // E029 LDA #$80 STA $2000 ; NMI on
        0xA0, 0x00,                       // E02E LDY #0
        0xEE, 0x00, 0x70,                 // E030 INC $7000
        0xAD, 0x00, 0x74,                 // E033 LDA $7400          ; its mirror
        0x99, 0x00, 0x03,                 // E036 STA $0300,Y
        0xB1, 0xF0,                       // E039 LDA ($F0),Y        ; second half
        0x18, 0x6D, 0x01, 0x70,           // E03B CLC ADC $7001
        0x91, 0xF2,                       // E03F STA ($F2),Y        ; second half, mirrored
        0x99, 0x00, 0x04,                 // E041 STA $0400,Y
        0x99, 0xFF, 0x71,                 // E044 STA $71FF,Y        ; across the halves
        0xAD, 0x02, 0x60,                 // E047 LDA $6002          ; open bus
        0x99, 0x00, 0x05,                 // E04A STA $0500,Y
        0xC8,                             // E04D INY
        0x4C, 0x30, 0xE0,                 // E04E JMP $E030
    ];
    #[rustfmt::skip]
    let nmi = [
        0x48, 0x8A, 0x48,                 // E080 PHA TXA PHA
        0xE6, 0x10, 0xA5, 0x10,           // E083 INC $10 LDA $10
        0x29, 0x07, 0xAA,                 // E087 AND #7 TAX
        0xBD, 0x00, 0xE1, 0x8D, 0x01, 0xA0, // E08A LDA $E100,X STA $A001 ; the halves' enables
        0xA5, 0x10, 0x4A, 0x4A, 0x4A,     // E090 LDA $10 LSR LSR LSR
        0x29, 0x03, 0xAA,                 // E095 AND #3 TAX
        0xBD, 0x08, 0xE1, 0x8D, 0x00, 0x80, // E098 LDA $E108,X STA $8000 ; bit 5 every 8 frames
        0x68, 0xAA, 0x68, 0x40,           // E09E PLA TAX PLA RTI
    ];
    let mut prg = vec![0xEA; 0x10000];
    let last = 0xE000;
    prg[last..][..main.len()].copy_from_slice(&main);
    prg[last + 0x80..][..nmi.len()].copy_from_slice(&nmi);
    prg[last + 0x100..][..8].copy_from_slice(&[0xF0, 0x30, 0xB0, 0x80, 0x50, 0x00, 0xC0, 0x70]);
    prg[last + 0x108..][..4].copy_from_slice(&[0x20, 0x26, 0x00, 0x27]);
    prg[last + 0x1FFA..].copy_from_slice(&[0x80, 0xE0, 0x00, 0xE0, 0xA1, 0xE0]);
    let cart = mmc6_cart(&prg);
    let what = "MMC6 RAM under compiled code";

    // The program does what it says: both halves of the RAM written, and the loop runs.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..40 {
        nes.run_frame();
    }
    let okfc_core::mapper::MapperSnapshot::Mmc6 { ram, .. } = nes.bus.mapper.snapshot() else {
        panic!("{what}: not an MMC6")
    };
    assert!(ram[0] != 0 && ram[0x200..].iter().any(|&b| b != 0), "{what}: the loop writes both halves");
    assert!(nes.bus.peek(0x10) >= 32, "{what}: NMIs through every $8000 value");

    let s = lockstep(&cart, 120, |_| 0, what);
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
}

/// NES-QJ (mapper 47) block switches under compiled code: each 8 KiB bank has its own code at
/// $8000 that counts where it runs, switches its own bank within the block through a fastmem
/// store to $8001, then switches the block through a store to $6000, which $A001 lets through
/// or not by turns, and counts where it went on. The NMI handler, in the last bank of both
/// blocks, switches the block under itself and under the code it interrupted. The background is
/// on, so the CHR blocks show.
#[test]
fn qj_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 32;
    let mut prg = vec![0xEA; BANKS * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03,                // 8000 INC $0300+b
            0xA9, 0x06, 0x8D, 0x00, 0x80, // 8003 LDA #$06 STA $8000 ; select R6
            0xA5, 0x10, 0x18, 0x69, 0x05, // 8008 LDA $10 CLC ADC #$05
            0x29, 0x0F, 0x85, 0x10,       // 800D AND #$0F STA $10  ; bank 0-15 of the block
            0x91, 0xF0,                   // 8011 STA ($F0),Y        ; switch $8000
            0xEE, 0x40 + b, 0x03,         // 8013 INC $0340+b (in the new bank)
            0xA6, 0x10, 0xBD, 0x80, 0xE0, // 8016 LDX $10 LDA $E080,X
            0x8D, 0x01, 0xA0,             // 801B STA $A001          ; writes reach $6000 or not
            0x8A, 0x8D, 0x00, 0x60,       // 801E TXA STA $6000      ; the block: bit 0 of $10
            0xEE, 0x80 + b, 0x03,         // 8022 INC $0380+b (in the new block, if it switched)
            0x4C, 0x00, 0x80,             // 8025 JMP $8000
        ];
        bank[..own.len()].copy_from_slice(&own);
    }
    // In the last bank of each block, after its own code: $E000 shows it, but that only runs
    // at $8000.
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x01, 0x85, 0xF0, 0xA9, 0x80, 0x85, 0xF1, // ($F0) -> $8001
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // Tiles $00-$FF in the nametable at $2000, and the background on.
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA2, 0x00, 0xA0, 0x04,       // LDX #0 LDY #4
        0x8A, 0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xF9, // TXA STA $2007 INX BNE
        0x88, 0xD0, 0xF6,             // DEY BNE
        0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x80, 0x8D, 0x00, 0x20, // NMI on, background at $0000
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0x4C, 0x00, 0x80,             // JMP $8000 (Y = 0)
    ]);
    let nmi = 0xE100 + code.len() as u16;
    let marker = code.len() + 16;
    #[rustfmt::skip]
    code.extend([
        0x48,                         // PHA
        0xEE, 0x00, 0x04,             // INC $0400
        0xA9, 0x80, 0x8D, 0x01, 0xA0, // LDA #$80 STA $A001
        0xAD, 0x00, 0x04, 0x8D, 0x00, 0x60, // LDA $0400 STA $6000 ; the block, under this code
        0xEE, 0x10, 0x04,             // INC $0410+block (in the new block's last bank)
        0x68,                         // PLA
    ]);
    let rti = 0xE100 + code.len() as u16;
    code.push(0x40);
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    for block in 0..2 {
        let fixed = (block * BANKS / 2 + BANKS / 2 - 1) * 0x2000;
        prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
        prg[fixed + 0x100 + marker] = 0x10 + block as u8;
        for x in 0..16 {
            prg[fixed + 0x80 + x] = [0x80, 0x80, 0xC0, 0x80, 0x00, 0x80, 0x80, 0x40][x % 8];
        }
        prg[fixed + 0x1FFA..fixed + 0x2000].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE1, rti_lo, rti_hi]);
    }
    let cart = qj_cart(&prg);
    let what = "NES-QJ switches under running code";

    // The program does what it says: the loop ran in, and switched to, banks of both blocks,
    // and the NMI handler went on in either block.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    let counted = |base: u16, b: u16| nes.bus.peek(base + b) != 0;
    for base in [0x0300, 0x0340, 0x0380] {
        let ran = |blk: u16| (16 * blk..16 * blk + 16).filter(|&b| counted(base, b)).count();
        assert!(ran(0) >= 4 && ran(1) >= 4, "{what}: ${base:04X}: {} and {} banks", ran(0), ran(1));
    }
    assert!(counted(0x0410, 0) && counted(0x0410, 1), "{what}: NMIs in both blocks");

    let s = lockstep(&cart, 120, |_| 0, what);
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
}

/// PAL-ZZ (mapper 37) block switches under compiled code: each 8 KiB bank has its own code at
/// $8000 that counts where it runs, switches its own bank through a fastmem store to $8001,
/// then switches the block, 0-7 in turn, through a store to $6000, which $A001 lets through or
/// not by turns, and counts where it went on. The NMI handler, in the last bank of every PRG
/// block (banks 7, 15 and 31), switches the block under itself and under the code it
/// interrupted. The background is on, so the CHR blocks show.
#[test]
fn zz_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 32;
    let mut prg = vec![0xEA; BANKS * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03,                // 8000 INC $0300+b
            0xA9, 0x06, 0x8D, 0x00, 0x80, // 8003 LDA #$06 STA $8000 ; select R6
            0xA5, 0x10, 0x18, 0x69, 0x05, // 8008 LDA $10 CLC ADC #$05
            0x29, 0x0F, 0x85, 0x10,       // 800D AND #$0F STA $10  ; R6 = 0-15
            0x91, 0xF0,                   // 8011 STA ($F0),Y        ; switch $8000
            0xEE, 0x40 + b, 0x03,         // 8013 INC $0340+b (in the new bank)
            0xA5, 0x11, 0x18, 0x69, 0x03, // 8016 LDA $11 CLC ADC #$03
            0x29, 0x0F, 0x85, 0x11, 0xAA, // 801B AND #$0F STA $11 TAX
            0xBD, 0x80, 0xE0,             // 8021 LDA $E080,X
            0x8D, 0x01, 0xA0,             // 8024 STA $A001          ; writes reach $6000 or not
            0x8A, 0x8D, 0x00, 0x60,       // 8027 TXA STA $6000      ; the block: bits 0-2 of $11
            0xEE, 0x80 + b, 0x03,         // 802B INC $0380+b (in the new block, if it switched)
            0x4C, 0x00, 0x80,             // 802E JMP $8000
        ];
        bank[..own.len()].copy_from_slice(&own);
    }
    // In the last bank of each PRG block, after its own code: $E000 shows it, but that only
    // runs at $8000.
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x01, 0x85, 0xF0, 0xA9, 0x80, 0x85, 0xF1, // ($F0) -> $8001
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // Tiles $00-$FF in the nametable at $2000, and the background on.
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA2, 0x00, 0xA0, 0x04,       // LDX #0 LDY #4
        0x8A, 0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xF9, // TXA STA $2007 INX BNE
        0x88, 0xD0, 0xF6,             // DEY BNE
        0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x80, 0x8D, 0x00, 0x20, // NMI on, background at $0000
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0x4C, 0x00, 0x80,             // JMP $8000 (Y = 0)
    ]);
    let nmi = 0xE100 + code.len() as u16;
    let marker = code.len() + 16;
    #[rustfmt::skip]
    code.extend([
        0x48,                         // PHA
        0xEE, 0x00, 0x04,             // INC $0400
        0xA9, 0x80, 0x8D, 0x01, 0xA0, // LDA #$80 STA $A001
        0xAD, 0x00, 0x04, 0x8D, 0x00, 0x60, // LDA $0400 STA $6000 ; the block, under this code
        0xEE, 0x10, 0x04,             // INC $0410+n (in the new block's last bank)
        0x68,                         // PLA
    ]);
    let rti = 0xE100 + code.len() as u16;
    code.push(0x40);
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    // $A001 for each value of $11: every block value (bits 0-2) gets through with one of them.
    #[rustfmt::skip]
    let ctl = [0x80, 0x80, 0xC0, 0x80, 0x00, 0x80, 0x80, 0x40, 0x80, 0x40, 0x80, 0x80, 0x80, 0x00, 0xC0, 0x80];
    for (n, last) in [7, 15, 31].into_iter().enumerate() {
        let fixed = last * 0x2000;
        prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
        prg[fixed + 0x100 + marker] = 0x10 + n as u8;
        prg[fixed + 0x80..][..ctl.len()].copy_from_slice(&ctl);
        prg[fixed + 0x1FFA..fixed + 0x2000].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE1, rti_lo, rti_hi]);
    }
    let cart = zz_cart(&prg);
    let what = "PAL-ZZ switches under running code";

    // The program does what it says: the loop ran in, and switched to, banks of every part of
    // PRG-ROM (16-23 only blocks 4-6 reach), and the NMI handler went on in every last bank.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    let counted = |base: u16, b: u16| nes.bus.peek(base + b) != 0;
    for base in [0x0300, 0x0340, 0x0380] {
        let ran = |part: u16| (8 * part..8 * part + 8).filter(|&b| counted(base, b)).count();
        let parts = [0, 1, 2, 3].map(ran);
        assert!(parts.iter().all(|&n| n >= 2), "{what}: ${base:04X}: {parts:?} banks");
    }
    assert!((0..3).all(|n| counted(0x0410, n)), "{what}: NMIs in every last bank");

    let s = lockstep(&cart, 120, |_| 0, what);
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
}

/// Mapper 153 switches the 256 KiB half of PRG-ROM, at $8000 and $C000 at once, under compiled
/// code: each 16 KiB bank has its own code at $8000 that counts where it runs, switches its own
/// bank within the half through a fastmem store to $8008, switches the half through a store to
/// $8000 and counts where it went on, then enables or disables the WRAM by turns and increments
/// $6000. The NMI handler, in the last bank of both halves, switches the half under itself and
/// under the code it interrupted, and the mirroring.
#[test]
fn bandai153_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 32;
    let mut prg = vec![0xEA; BANKS * 0x4000];
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03,                // 8000 INC $0300+b
            0xA5, 0x10, 0x18, 0x69, 0x05, // 8003 LDA $10 CLC ADC #$05
            0x29, 0x0F, 0x85, 0x10,       // 8008 AND #$0F STA $10  ; bank 0-15 of the half
            0x91, 0xF0,                   // 800C STA ($F0),Y        ; switch $8000
            0xEE, 0x40 + b, 0x03,         // 800E INC $0340+b (in the new bank)
            0xA5, 0x11, 0x49, 0x01, 0x85, 0x11, // 8011 LDA $11 EOR #$01 STA $11
            0x8D, 0x00, 0x80,             // 8017 STA $8000          ; the half: bit 0 of $11
            0xEE, 0x80 + b, 0x03,         // 801A INC $0380+b (in the other half)
            0x0A, 0x0A, 0x0A, 0x0A, 0x0A, // 801D ASL x5             ; $20 or 0
            0x8D, 0x0D, 0x80,             // 8022 STA $800D          ; WRAM on or off
            0xEE, 0x00, 0x60,             // 8025 INC $6000          ; counts while it is on
            0xAD, 0x01, 0x60, 0x8D, 0x00, 0x05, // 8028 LDA $6001 STA $0500
            0x4C, 0x00, 0x80,             // 802E JMP $8000
        ];
        bank[..own.len()].copy_from_slice(&own);
    }
    // In the last bank of each half, after its own code: $C000 shows it, but that only runs at
    // $8000.
    #[rustfmt::skip]
    let code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x08, 0x85, 0xF0, 0xA9, 0x80, 0x85, 0xF1, // ($F0) -> $8008
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x80, 0x8D, 0x00, 0x20, // NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00,                   // LDY #$00
        0x4C, 0x00, 0x80,             // JMP $8000
    ];
    let nmi = 0xC100 + code.len() as u16;
    let marker = code.len() + 14;
    let mut code = code;
    #[rustfmt::skip]
    code.extend([
        0x48,                         // PHA
        0xEE, 0x00, 0x04,             // INC $0400
        0xA5, 0x11, 0x49, 0x01, 0x85, 0x11, // LDA $11 EOR #$01 STA $11
        0x8D, 0x00, 0x80,             // STA $8000 ; the half, under this code
        0xEE, 0x10, 0x04,             // INC $0410+half (in the new half's last bank)
        0x8D, 0x09, 0x80,             // STA $8009 ; mirroring
        0x68,                         // PLA
    ]);
    let rti = 0xC100 + code.len() as u16;
    code.push(0x40);
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    for half in 0..2 {
        let fixed = (half * BANKS / 2 + BANKS / 2 - 1) * 0x4000;
        prg[fixed + 0x100..][..code.len()].copy_from_slice(&code);
        prg[fixed + 0x100 + marker] = 0x10 + half as u8;
        prg[fixed + 0x3FFA..fixed + 0x4000].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xC1, rti_lo, rti_hi]);
    }
    let cart = bandai153_cart(&prg);
    let what = "mapper 153 switches under running code";

    // The program does what it says: the loop ran in, and switched to, banks of both halves,
    // the NMI handler went on in either half, and the WRAM counted while it was on.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    let counted = |base: u16, b: u16| nes.bus.peek(base + b) != 0;
    for base in [0x0300, 0x0340, 0x0380] {
        let ran = |half: u16| (16 * half..16 * half + 16).filter(|&b| counted(base, b)).count();
        assert!(ran(0) >= 4 && ran(1) >= 4, "{what}: ${base:04X}: {} and {} banks", ran(0), ran(1));
    }
    assert!(counted(0x0410, 0) && counted(0x0410, 1), "{what}: NMIs in both halves");
    assert!(nes.bus.peek(0x6000) != 0, "{what}: WRAM");

    let s = lockstep(&cart, 120, |_| 0, what);
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{what}: {s:?}");
}

/// Mappers 70 and 152 switch the bank at $8000 together with the CHR bank (and on 152 the
/// one-screen page): each bank has its own code at $8000 (counting where it runs) that switches
/// its own bank through a fastmem store (`STA ($F0),Y`) and then through a static store, and
/// the NMI handler switches under whatever code it interrupted. The background is on, so the
/// CHR and page switches show. The boards always have bus conflicts.
#[test]
fn bandai74161_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 8;
    let mut prg = vec![0xEA; BANKS * 0x4000];
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // 8000 INC $0300+b
            0x98, 0x18, 0x69, 0x1D, 0xA8, // 8003 TYA CLC ADC #$1D TAY
            0xB1, 0xF0, // 8008 LDA ($F0),Y
            0x91, 0xF0, // 800A STA ($F0),Y        ; latch Y: page, PRG and CHR bank
            0xEE, 0x10 + b, 0x03, // 800C INC $0310+b (in the new bank)
            0xA9, 0xA2, 0x8D, 0xA2, 0xFE, // 800F LDA #$A2 / STA $FEA2 ; PRG bank 2
            0xEE, 0x20 + b, 0x03, // 8014 INC $0320+b (bank 2's code)
            0x4C, 0x00, 0x80, // 8017 JMP $8000
        ];
        bank[..own.len()].copy_from_slice(&own);
    }
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0, // LDA #$00 / STA $F0
        0xA9, 0xFE, 0x85, 0xF1, // LDA #$FE / STA $F1   ; ($F0) -> table at $FE00
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // CIRAM page 1 full of tile $FF, which latch bit 7 shows at $2400 on mapper 152 (and
    // vertical mirroring on mapper 70; page 0 holds tile 0), so that the page switches show too.
    #[rustfmt::skip]
    code.extend([
        0xA9, 0x80, 0x8D, 0x80, 0xFE, // LDA #$80 / STA $FE80
        0xA9, 0x24, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2400
        0xA9, 0xFF, 0xA2, 0x00, 0xA0, 0x04, // LDA #$FF LDX #0 LDY #4
        0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA, // STA $2007 INX BNE
        0x88, 0xD0, 0xF7, // DEY BNE
        0xA9, 0x00, 0x8D, 0x00, 0xFE, // LDA #$00 / STA $FE00
        0xA9, 0x80, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20, // scroll X 128 (left half $2000) ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0x80, // JMP $8000
    ]);
    let nmi = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xA9, 0x54, 0x8D, 0x54, 0xFE, // LDA #$54 / STA $FE54 ; PRG bank 5, CHR bank 4
        0x68, // PLA
    ]);
    let rti = 0xE000 + code.len() as u16;
    code.push(0x40);
    let fixed = (BANKS - 1) * 0x4000;
    prg[fixed + 0x2000..][..code.len()].copy_from_slice(&code);
    for n in 0..=0xFFu8 {
        prg[fixed + 0x3E00 + usize::from(n)] = n;
    }
    let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
    prg[fixed + 0x3FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE0, rti_lo, rti_hi]);
    for mapper in [70, 152] {
        let cart = bandai74161_cart(&prg, mapper);
        // The program does what it says: after the first round, the loop starts in bank 2 or
        // (after an NMI) bank 5, and every bank was switched to.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
        assert_eq!((counts[0], counts[1]), (1, 0), "mapper {mapper}: loop starts: {counts:?}");
        assert!((0..BANKS as u16).all(|b| nes.bus.peek(0x0310 + b) != 0), "mapper {mapper}: switch targets");
        assert!(nes.bus.peek(0x0400) >= 2, "mapper {mapper}: NMIs");

        let s = lockstep(&cart, 120, |_| 0, &format!("mapper {mapper} switches under running code"));
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
    }
}

/// Mappers 72 and 92 load the switchable PRG bank (at $8000 on mapper 72, $C000 on 92, whose
/// fixed bank is the first one at $8000) when latch bit 7 rises and the CHR bank when bit 6
/// does, so a store switches banks or not depending on the store before it. Each bank has its
/// own code at the start of the switchable window (counting where it runs) that clears the
/// strobes through an indexed store, sets latch Y through a fastmem store (`STA ($F0),Y`),
/// which switches the PRG bank, the CHR bank, both or neither, then switches to bank 2 through
/// static stores; the NMI handler sets both strobes under whatever code it interrupted, so that
/// the interrupted code's next store with a strobe set may load nothing. On mapper 92 the CPU
/// takes the NMI vector from the switchable bank. The background is on, so the CHR switches
/// show. The boards always have bus conflicts.
#[test]
fn jf17_strobes_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    for (mapper, banks) in [(72u8, 8usize), (92, 16)] {
        // Where the switchable and the fixed bank show, and which bank is fixed.
        let (window, fixed_at, fixed) = if mapper == 72 { (0x80, 0xC0, banks - 1) } else { (0xC0, 0x80, 0) };
        let table = fixed_at + 0x3E;
        let code_at = u16::from(fixed_at + 0x20) << 8;
        let mut prg = vec![0xEA; banks * 0x4000];
        for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
            let b = b as u8;
            #[rustfmt::skip]
            let own = [
                0xEE, b, 0x03, // +00 INC $0300+b
                0x98, 0x18, 0x69, 0x1D, 0xA8, // +03 TYA CLC ADC #$1D TAY
                0x29, 0x3F, 0xAA, // +08 AND #$3F TAX
                0xBD, 0x00, table, 0x9D, 0x00, table, // +0B LDA table,X / STA table,X ; strobes clear
                0xB1, 0xF0, // +11 LDA ($F0),Y
                0x91, 0xF0, // +13 STA ($F0),Y        ; latch Y: rising strobes load bank Y
                0xEE, 0x10 + b, 0x03, // +15 INC $0310+b (in the new bank)
                0xA9, 0x00, 0x8D, 0x00, table, // +18 LDA #$00 / STA table
                0xA9, 0x82, 0x8D, 0x82, table, // +1D LDA #$82 / STA table+$82 ; PRG bank 2
                0xEE, 0x20 + b, 0x03, // +22 INC $0320+b (bank 2's code)
                0x4C, 0x00, window, // +25 JMP window
            ];
            bank[..own.len()].copy_from_slice(&own);
        }
        #[rustfmt::skip]
        let mut code = vec![
            0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
            0xA9, 0x00, 0x85, 0xF0, // LDA #$00 / STA $F0
            0xA9, table, 0x85, 0xF1, // LDA #table / STA $F1   ; ($F0) -> table
            0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
            0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
            0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
        ];
        for color in [0x0F, 0x16, 0x2A, 0x30] {
            code.extend([0xA9, color, 0x8D, 0x07, 0x20]);
        }
        #[rustfmt::skip]
        code.extend([
            0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
            0xA0, 0x08, 0xA2, 0x00, // LDY #8 LDX #0
            0x8A, 0x8D, 0x07, 0x20, // TXA STA $2007       ; tiles and attributes
            0xE8, 0xD0, 0xF9, // INX BNE
            0x88, 0xD0, 0xF6, // DEY BNE
            0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
            0xA9, 0x80, 0x8D, 0x00, 0x20, // LDA #$80 / STA $2000 ; NMI on
            0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
            0xA0, 0x00, // LDY #$00
            0x4C, 0x00, window, // JMP window
        ]);
        let nmi = code_at + code.len() as u16;
        #[rustfmt::skip]
        code.extend([
            0x48, // PHA
            0xEE, 0x00, 0x04, // INC $0400
            0xA9, 0x05, 0x8D, 0x05, table, // LDA #$05 / STA table+$05 ; strobes clear
            0xA9, 0xC5, 0x8D, 0xC5, table, // LDA #$C5 / STA table+$C5 ; PRG bank 5, CHR bank 5
            0x68, // PLA
        ]);
        let rti = code_at + code.len() as u16;
        code.push(0x40);
        let fixed = fixed * 0x4000;
        prg[fixed + 0x2000..][..code.len()].copy_from_slice(&code);
        for n in 0..=0xFFu8 {
            prg[fixed + 0x3E00 + usize::from(n)] = n;
        }
        let ([nmi_lo, nmi_hi], [reset_lo, reset_hi]) = (nmi.to_le_bytes(), code_at.to_le_bytes());
        let [rti_lo, rti_hi] = rti.to_le_bytes();
        for bank in prg.chunks_mut(0x4000) {
            bank[0x3FFA..].copy_from_slice(&[nmi_lo, nmi_hi, reset_lo, reset_hi, rti_lo, rti_hi]);
        }
        let cart = jf17_cart(&prg, mapper);
        // The program does what it says: after the first round, the loop starts in bank 2 or
        // (after an NMI) bank 5, and every bank was switched to.
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..6 {
            nes.run_frame();
        }
        let counts: Vec<u8> = (0..banks as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
        assert_eq!((counts[0], counts[1]), (1, 0), "mapper {mapper}: loop starts: {counts:?}");
        assert!((0..banks as u16).all(|b| nes.bus.peek(0x0310 + b) != 0), "mapper {mapper}: switch targets");
        assert!(nes.bus.peek(0x0400) >= 2, "mapper {mapper}: NMIs");

        let s = lockstep(&cart, 120, |_| 0, &format!("mapper {mapper} switches under running code"));
        assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
    }
}

/// Mapper 77 switches all of $8000-$FFFF with its latch's low nibble and the CHR-ROM bank at
/// PPU $0000 with the high one: each bank has its own code at $C000 (counting where it runs)
/// that switches through a fastmem store (`STA ($F2),Y`) and then through a static store, and
/// the NMI handler switches under whatever code it interrupted. The background is on, so the
/// CHR switches show. The board always has bus conflicts: the values come from a table at
/// $FF00 that holds each one.
#[test]
fn lrog017_switches_replace_the_running_code() {
    if !Jit::supported() {
        return;
    }
    const BANKS: usize = 4;
    let mut prg = vec![0xEA; BANKS * 0x8000];
    #[rustfmt::skip]
    let mut common = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x85, 0xF0, 0x85, 0xF2, // LDA #$00 / STA $F0 / STA $F2
        0xA9, 0xFF, 0x85, 0xF1, 0x85, 0xF3, // LDA #$FF / STA $F1 / STA $F3 ; both -> $FF00
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 / BPL
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x30] {
        common.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    common.extend([
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA0, 0x10, 0xA2, 0x00, // LDY #16 LDX #0
        0x8A, 0x8D, 0x07, 0x20, // TXA STA $2007       ; the four nametables
        0xE8, 0xD0, 0xF9, // INX BNE
        0x88, 0xD0, 0xF6, // DEY BNE
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x80, 0x8D, 0x00, 0x20, // LDA #$80 / STA $2000 ; NMI on
        0xA9, 0x0A, 0x8D, 0x01, 0x20, // LDA #$0A / STA $2001 ; background on
        0xA0, 0x00, // LDY #$00
        0x4C, 0x00, 0xC0, // JMP $C000
    ]);
    let nmi = 0xE000 + common.len() as u16;
    #[rustfmt::skip]
    common.extend([
        0x48, // PHA
        0xEE, 0x00, 0x04, // INC $0400
        0xA9, 0x52, 0x8D, 0x52, 0xFF, // LDA #$52 / STA $FF52 ; PRG bank 2, CHR bank 5
        0x68, // PLA
    ]);
    let rti = 0xE000 + common.len() as u16;
    common.push(0x40);
    for (b, bank) in prg.chunks_mut(0x8000).enumerate() {
        let b = b as u8;
        #[rustfmt::skip]
        let own = [
            0xEE, b, 0x03, // C000 INC $0300+b
            0x98, 0x18, 0x69, 0x1D, 0x29, 0xF3, 0xA8, // C003 TYA CLC ADC #$1D AND #$F3 TAY
            0xB1, 0xF0, // C00A LDA ($F0),Y
            0x91, 0xF2, // C00C STA ($F2),Y        ; PRG bank Y & 3, CHR bank Y >> 4
            0xEE, 0x10 + b, 0x03, // C00E INC $0310+b (in the new bank)
            0xA9, 0x01, 0x8D, 0x01, 0xFF, // C011 LDA #$01 / STA $FF01 ; PRG bank 1, CHR bank 0
            0xEE, 0x20 + b, 0x03, // C016 INC $0320+b (bank 1's code)
            0x4C, 0x00, 0xC0, // C019 JMP $C000
        ];
        bank[0x4000..][..own.len()].copy_from_slice(&own);
        bank[0x6000..][..common.len()].copy_from_slice(&common);
        for n in 0..0xFAu8 {
            bank[0x7F00 + usize::from(n)] = n;
        }
        let ([nmi_lo, nmi_hi], [rti_lo, rti_hi]) = (nmi.to_le_bytes(), rti.to_le_bytes());
        bank[0x7FFA..].copy_from_slice(&[nmi_lo, nmi_hi, 0x00, 0xE0, rti_lo, rti_hi]);
    }
    let cart = lrog017_cart(&prg);
    // The program does what it says: after the first round, the loop starts in bank 1 or
    // (after an NMI) bank 2, and every bank was switched to.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
    assert_eq!((counts[0], counts[3]), (1, 0), "loop starts: {counts:?}");
    assert!((0..BANKS as u16).all(|b| nes.bus.peek(0x0310 + b) != 0), "switch targets");
    assert!(nes.bus.peek(0x0400) >= 2, "NMIs");

    let s = lockstep(&cart, 120, |_| 0, "mapper 77 switches under running code");
    assert!(s.blocks_compiled > 0 && s.fastmem_faults > 0, "{s:?}");
}

/// A program that copies `routine` to RAM at `at`, sets S to `s` and runs the routine with
/// X = 0. The routine ends with JMP $9000, where X is stored to $0300.
fn ram_routine_cart(at: u16, s: u8, routine: &[u8]) -> Cartridge {
    let mut code = vec![0x78, 0xD8, 0xA2, s, 0x9A]; // SEI CLD LDX #s TXS
    for (i, &b) in routine.iter().chain(&[0x4C, 0x00, 0x90]).enumerate() {
        let [lo, hi] = (at + i as u16).to_le_bytes();
        code.extend_from_slice(&[0xA9, b, 0x8D, lo, hi]); // LDA #b STA at+i
    }
    let [lo, hi] = at.to_le_bytes();
    code.extend_from_slice(&[0xA2, 0x00, 0x4C, lo, hi]); // LDX #0 JMP at
    let mut prg = vec![0xEA; 0x8000];
    prg[..code.len()].copy_from_slice(&code);
    prg[0x1000..0x1006].copy_from_slice(&[0x8E, 0x00, 0x03, 0x4C, 0x00, 0x90]); // STX $0300 JMP $9000
    prg[0x7FFC..0x7FFE].copy_from_slice(&[0x00, 0x80]);
    cart_from_prg(&prg)
}

/// Code in RAM that rewrites an instruction further down its own block, with a store and
/// with a push into the stack page. Compiled code must not run the old instruction.
#[test]
fn stores_into_later_code_of_the_same_block() {
    if !Jit::supported() {
        return;
    }
    // LDA #$34; STA $0286: the INX at $0285 survives, the NOP at $0286 becomes NOP $4C,X.
    let store = ram_routine_cart(0x0280, 0xFF, &[0xA9, 0x34, 0x8D, 0x86, 0x02, 0xE8, 0xEA]);
    lockstep(&store, 3, |_| 0, "store into later code");
    // PHP with S = $81 writes P ($36) over the NOP at $0181: ROL $E8,X eats the INX.
    let push = ram_routine_cart(0x0180, 0x81, &[0x08, 0xEA, 0xE8]);
    lockstep(&push, 3, |_| 0, "push into later code");
}

/// A JMP in RAM or PRG-RAM whose target the program replaces before each jump, as Teenage Mutant
/// Ninja Turtles does: compiled code reads the target as it jumps, and is not compiled again. One
/// target is code in RAM, and one is $5000, where nothing answers the CPU: it reads what the JMP
/// left on the bus, the target's high byte, as BVC $5052, and goes on that way to $6004.
#[test]
fn jumps_in_writable_memory_take_new_targets() {
    if !Jit::supported() {
        return;
    }
    const LOOP: u16 = 0x8080;
    let [loop_lo, loop_hi] = LOOP.to_le_bytes();
    // INC $0300+n JMP loop: what each target runs.
    let counts = |n: u8| [0xEE, n, 0x03, 0x4C, loop_lo, loop_hi];
    for at in [0x0050u16, 0x0850, 0x6100] {
        let [lo, hi] = at.to_le_bytes();
        let mut code = vec![0x78, 0xD8, 0xA9, 0x4C, 0x8D, lo, hi]; // SEI CLD LDA #$4C STA at
        for (addr, routine) in [(0x0200u16, counts(2)), (0x6004, counts(3))] {
            for (i, b) in (addr..).zip(routine) {
                let [lo, hi] = i.to_le_bytes();
                code.extend([0xA9, b, 0x8D, lo, hi]); // LDA #b STA addr+i
            }
        }
        code.extend([0xA2, 0x00, 0x4C, loop_lo, loop_hi]); // LDX #0 JMP loop
        let mut prg = vec![0xEA; 0x8000];
        assert!(code.len() <= usize::from(LOOP - 0x8000));
        prg[..code.len()].copy_from_slice(&code);
        #[rustfmt::skip]
        prg[0x80..0x99].copy_from_slice(&[
            0xB8,                               // loop: CLV
            0xBD, 0x00, 0x90, 0x8D, lo + 1, hi, // LDA $9000,X STA at+1
            0xBD, 0x04, 0x90, 0x8D, lo + 2, hi, // LDA $9004,X STA at+2
            0xE8, 0xE0, 0x04, 0xD0, 0x02,       // INX CPX #4 BNE +2
            0xA2, 0x00,                         // LDX #0
            0x4C, lo, hi, 0x00, 0x00,           // JMP at
        ]);
        prg[0x100..0x106].copy_from_slice(&counts(0));
        prg[0x110..0x116].copy_from_slice(&counts(1));
        prg[0x1000..0x1008].copy_from_slice(&[0x00, 0x10, 0x00, 0x00, 0x81, 0x81, 0x02, 0x50]);
        prg[0x7FFC..0x7FFE].copy_from_slice(&[0x00, 0x80]);
        let cart = cart_from_prg(&prg);
        let what = format!("JMP at ${at:04X}");
        let s = lockstep_by_steps(&cart, 2, &what);
        assert_eq!(s.self_modified, 0, "{what}: {s:?}");
        assert!((5..30).contains(&s.blocks_compiled), "{what}: {s:?}");

        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..2 {
            nes.run_frame();
        }
        let ran: Vec<u8> = (0..4).map(|n| nes.bus.peek(0x0300 + n)).collect();
        assert!(ran.iter().all(|&n| n >= 50 && n - ran[3] <= 1), "{what}: each target ran in its turn: {ran:?}");
    }
}

/// A call in compiled code goes to the block of a routine in RAM, until the program rewrites it:
/// from INC $10 to INC $11 and back every 200 calls. The call must not go to the block of the old
/// code any more then, which would find its code changed at every one.
#[test]
fn calls_of_a_routine_that_changes() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x8000];
    #[rustfmt::skip]
    let code = [
        0x78, 0xD8,                                     // 8000 SEI CLD
        0xA9, 0xE6, 0x8D, 0x00, 0x02,                   // 8002 LDA #$E6 STA $0200: INC $10
        0xA9, 0x10, 0x8D, 0x01, 0x02,                   // 8007 LDA #$10 STA $0201
        0xA9, 0x60, 0x8D, 0x02, 0x02,                   // 800C LDA #$60 STA $0202: RTS
        0xA2, 0xC8,                                     // 8011 LDX #200
        0x20, 0x00, 0x02, 0xCA, 0xD0, 0xFA,             // 8013 JSR $0200 DEX BNE $8013
        0xAD, 0x01, 0x02, 0x49, 0x01, 0x8D, 0x01, 0x02, // 8019 LDA $0201 EOR #1 STA $0201
        0xE6, 0x12, 0x4C, 0x11, 0x80,                   // 8021 INC $12 JMP $8011
    ];
    prg[..code.len()].copy_from_slice(&code);
    prg[0x7FFC..0x7FFE].copy_from_slice(&[0x00, 0x80]);
    let cart = cart_from_prg(&prg);
    let s = lockstep(&cart, 10, |_| 0, "calls of a routine that changes");
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    let rewrites = u64::from(nes.bus.peek(0x0012));
    assert!(rewrites > 40, "{rewrites} rewrites");
    assert!(s.self_modified.abs_diff(rewrites) <= 1, "{rewrites} rewrites: {s:?}");
}

/// Blocks that always follow each other are compiled together, up to one in RAM, which the
/// program writes on the way there. They go round, also in a cache that does not hold them all,
/// and then without the one in RAM as well, where nothing else ends the compilation.
#[test]
fn blocks_compiled_ahead() {
    if !Jit::supported() {
        return;
    }
    // $8000+128n: 40 times INC $10+n, then JMP to the next; the last one writes INC $0F JMP $8000
    // to $0200 and jumps there.
    const BLOCKS: usize = 100;
    let mut prg = vec![0xEA; 0x8000];
    for (n, block) in prg.chunks_mut(0x80).take(BLOCKS).enumerate() {
        for insn in block.chunks_mut(2).take(40) {
            insn.copy_from_slice(&[0xE6, 0x10 + n as u8]);
        }
        let [lo, hi] = (0x8000 + 0x80 * (n as u16 + 1)).to_le_bytes();
        block[80..83].copy_from_slice(&[0x4C, lo, hi]);
    }
    let mut code = Vec::new();
    for (i, b) in (0..).zip([0xE6, 0x0F, 0x4C, 0x00, 0x80]) {
        code.extend([0xA9, b, 0x8D, i, 0x02]); // LDA #b STA $0200+i
    }
    code.extend([0x4C, 0x00, 0x02]); // JMP $0200
    prg[0x80 * BLOCKS..][..code.len()].copy_from_slice(&code);
    prg[0x7FFC..0x7FFE].copy_from_slice(&[0x00, 0x80]);
    let cart = cart_from_prg(&prg);
    let s = lockstep(&cart, 10, |_| 0, "a round of blocks");
    assert_eq!((s.flushes, s.self_modified), (0, 0), "{s:?}");
    let config = JitConfig { cache_size: 64 * 1024, ..CHAINED };
    let mut rom_only = prg.clone();
    rom_only[0x80 * BLOCKS..][..3].copy_from_slice(&[0x4C, 0x00, 0x80]); // JMP $8000
    for (cart, what) in [(&cart, "through RAM"), (&cart_from_prg(&rom_only), "in ROM")] {
        let s = lockstep_with(config, cart, 10, |_| 0, &format!("a round of blocks {what} in a 64 KiB cache"));
        assert!(s.flushes > 2, "{what}: {s:?}");
    }

    // Compiled code runs the whole round at once, and the block in RAM is compiled at its end: not
    // before, when other code lay there.
    let mut nes = Nes::new(&cart).unwrap();
    for (i, b) in (0x0200..).zip([0xE6, 0x0E, 0x4C, 0x00, 0x80]) {
        assert!(nes.bus.arena.poke(i, b));
    }
    let mut jit = Jit::new(CHAINED).unwrap();
    jit.step(&mut nes);
    let s = jit.stats();
    assert_eq!((s.dispatches, s.blocks_compiled, s.self_modified), (1, BLOCKS as u64 + 2, 0), "{s:?}");
}

/// The interpreter runs code that is new up to a jump, and code that ran before is compiled, with
/// what always follows it in ROM. Where compiled code goes on in code that is new, that runs in the
/// interpreter too, and is linked the next time.
#[test]
fn new_code_is_interpreted_once() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x8000];
    prg[..6].copy_from_slice(&[0xA2, 0x05, 0xE8, 0x4C, 0x10, 0x80]); // LDX #5 INX JMP $8010
    prg[0x10..0x15].copy_from_slice(&[0xE6, 0x11, 0x4C, 0x00, 0x02]); // INC $11 JMP $0200
    prg[0x20..0x26].copy_from_slice(&[0xE6, 0x12, 0xCA, 0x4C, 0x00, 0x80]); // INC $12 DEX JMP $8000
    prg[0x7FFC..0x7FFE].copy_from_slice(&[0x00, 0x80]);
    let cart = cart_from_prg(&prg);
    let (mut reference, mut nes) = (Nes::new(&cart).unwrap(), Nes::new(&cart).unwrap());
    for console in [&mut reference, &mut nes] {
        // LDA $10 BNE $0207 JMP $8000; 0207 JMP $8020
        for (i, b) in (0x0200..).zip([0xA5, 0x10, 0xD0, 0x03, 0x4C, 0x00, 0x80, 0x4C, 0x20, 0x80]) {
            assert!(console.bus.arena.poke(i, b));
        }
    }
    let mut jit = Jit::new(JitConfig::default()).unwrap();
    // After each slice: where it ended, the instructions that the interpreter ran so far, and where
    // there are blocks. All is before the first event.
    let mut slice = |nes: &mut Nes| {
        jit.step(nes);
        let compiled = |pc: &u16| jit.block_info(nes, *pc).is_some_and(|b| b.host.is_some());
        let blocks: Vec<u16> = (0x0200..0x020A).chain(0x8000..0x8026).filter(compiled).collect();
        (nes.cpu.pc, jit.stats().interpreted, blocks)
    };
    assert_eq!(slice(&mut nes), (0x8010, 3, vec![]));
    assert_eq!(slice(&mut nes), (0x0200, 5, vec![]));
    // The branch is not taken, and the JMP after it runs in the same go.
    assert_eq!(slice(&mut nes), (0x8000, 8, vec![]));
    let round = [0x0200, 0x8000, 0x8010];
    assert_eq!(slice(&mut nes), (0x0200, 8, round.to_vec()));
    // Now the branch is taken.
    while reference.cycles() < nes.cycles() {
        reference.step();
    }
    for console in [&mut reference, &mut nes] {
        console.bus.arena.poke(0x10, 1);
    }
    assert_eq!(slice(&mut nes), (0x0207, 8, round.to_vec()));
    assert_eq!(slice(&mut nes), (0x8020, 9, round.to_vec()));
    assert_eq!(slice(&mut nes), (0x8000, 12, round.to_vec()));
    // A JMP in RAM may lead elsewhere the next time, and nothing is compiled ahead of it.
    let round = [0x0200, 0x0207, 0x8000, 0x8010];
    assert_eq!(slice(&mut nes), (0x0207, 12, round.to_vec()));
    assert_eq!(slice(&mut nes), (0x8020, 12, round.to_vec()));
    assert_eq!(slice(&mut nes).2, [&round[..], &[0x8020]].concat());
    while reference.cycles() < nes.cycles() {
        reference.step();
    }
    assert_eq!((nes.cycles(), nes.cpu), (reference.cycles(), reference.cpu));
}

/// A frame ends where it does with the interpreter in code that is new and jumps nowhere: 32 KB of
/// NOPs, which take more than two.
#[test]
fn frames_end_in_new_code() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x8000];
    prg[0x7FF0..0x7FF3].copy_from_slice(&[0x4C, 0x00, 0x80]); // JMP $8000
    prg[0x7FFC..0x7FFE].copy_from_slice(&[0x00, 0x80]);
    lockstep(&cart_from_prg(&prg), 6, |_| 0, "NOPs");
}

/// The interpreter runs the instructions of a block that an event may come in, one by one up to the
/// event. They get no blocks of their own, which would reach as far and be refused in turn: only
/// the first instruction after the event does.
#[test]
fn blocks_that_an_event_may_come_in() {
    if !Jit::supported() {
        return;
    }
    let long = [0xF6, 0x10].repeat(40); // INC $10,X: the loops with it are none that wait
    // Each program, and where its own blocks are.
    let programs: [(&str, Vec<u8>, &[u16]); 4] = [
        // Three NOPs, in which the first event comes, and then the round.
        ("compiled code goes round", [&[0xEA; 3], &long[..], &[0x4C, 0x03, 0x80]].concat(), &[0x8000, 0x8003]),
        // SEI, which is interpreted, comes before the block.
        ("the dispatcher enters it", [&[0x78], &long[..], &[0x4C, 0x00, 0x80]].concat(), &[0x8001]),
        // LDA $10; ORA $11; ORA $12; ORA $13; ORA $14; BEQ $8000
        ("a loop that waits", vec![0xA5, 0x10, 0x05, 0x11, 0x05, 0x12, 0x05, 0x13, 0x05, 0x14, 0xF0, 0xF4], &[0x8000]),
        // LDA $2002; AND #$40; AND $11; ORA $12; ORA $13; BEQ $8000: not compiled
        ("a loop that polls", vec![0xAD, 0x02, 0x20, 0x29, 0x40, 0x25, 0x11, 0x05, 0x12, 0x05, 0x13, 0xF0, 0xF3], &[]),
    ];
    for (what, code, own) in programs {
        let mut prg = vec![0xEA; 0x8000];
        prg[..code.len()].copy_from_slice(&code);
        prg[0x7FFC..0x7FFE].copy_from_slice(&[0x00, 0x80]);
        let cart = cart_from_prg(&prg);
        lockstep(&cart, 10, |_| 0, what);

        let mut nes = Nes::new(&cart).unwrap();
        let mut jit = Jit::new(CHAINED).unwrap();
        // Where blocks may be so far.
        let mut starts = std::collections::BTreeSet::from_iter(own.iter().copied());
        let mut event = nes.bus.next_event_cycle();
        for _ in 0..8 {
            while nes.bus.next_event_cycle() == event {
                jit.step(&mut nes);
            }
            let compiled = |pc: &u16| jit.block_info(&nes, *pc).is_some_and(|b| b.host.is_some());
            let blocks: Vec<_> = (0x8000..0x8000 + code.len() as u16).filter(compiled).collect();
            assert!(blocks.iter().all(|pc| starts.contains(pc)), "{what}: {blocks:X?}, not only at {starts:X?}");
            event = nes.bus.next_event_cycle();
            starts.insert(nes.cpu.pc);
        }
        assert!(starts.len() > 3, "{what}: the events came at {starts:X?}");
    }
}

/// JSR reads the high byte of its target after pushing the return address, so in the stack
/// page the push can replace it. Here JSR $9083 at $0180 with S = $82 pushes $01 over its
/// own $90 and goes to $0183, the INX after it, instead.
#[test]
fn jsr_whose_push_replaces_its_target() {
    if !Jit::supported() {
        return;
    }
    let cart = ram_routine_cart(0x0180, 0x82, &[0x20, 0x83, 0x90, 0xE8]);
    lockstep(&cart, 3, |_| 0, "JSR pushing over its target");
    let mut nes = Nes::new(&cart).unwrap();
    let mut jit = Jit::new(CHAINED).unwrap();
    for _ in 0..3 {
        jit.run_frame(&mut nes);
    }
    assert_eq!(nes.bus.peek(0x0300), 1, "the INX ran");
}

/// [`lockstep`], then the same frames without chaining, compared after every step: an access
/// that has compiled code stop then does so on the way to the dispatcher, not at the block that
/// follows.
fn lockstep_by_steps(cart: &Cartridge, frames: u64, what: &str) -> okfc_jit::JitStats {
    let (mut reference, mut nes) = (Nes::new(cart).unwrap(), Nes::new(cart).unwrap());
    let mut jit = Jit::new(UNCHAINED).unwrap();
    for frame in 0..frames {
        if let Err(e) = lockstep::run_frame_compared(&mut reference, &mut nes, &mut jit) {
            panic!("{what}, step by step: frame {frame}: {e}");
        }
    }
    lockstep(cart, frames, |_| 0, what)
}

/// The comparison after every step finds no difference on boards that the PPU drives as it renders:
/// the MMC3's and the TC0690's A12 and the MMC5's scanlines. The PPU runs lazily, and only the
/// interpreter's is brought up to each instruction for its trace.
#[test]
fn steps_compare_boards_that_the_ppu_drives() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78,                             // E000 SEI
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // E001 BIT $2002 BPL E001
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // E006 BIT $2002 BPL E006
        0xA9, 0x08, 0x8D, 0x00, 0x20,     // E00B LDA #$08 STA $2000 ; sprites at $1000
        0xA9, 0x1E, 0x8D, 0x01, 0x20,     // E010 LDA #$1E STA $2001 ; rendering on
        0xE6, 0x10, 0x4C, 0x15, 0xE0,     // E015 INC $10 JMP E015
    ];
    let mut prg = vec![0xEA; 0x20000];
    prg[0x1E000..][..code.len()].copy_from_slice(&code);
    prg[0x1FFFC..0x1FFFE].copy_from_slice(&[0x00, 0xE0]);
    let boards = [("MMC3", mmc3_cart(&prg)), ("TC0690", tc0190_cart(&prg, 48)), ("MMC5", mmc5_cart(&prg))];
    for (board, cart) in boards {
        lockstep_by_steps(&cart, 6, board);
    }
}

/// Accesses of compiled code that raise an interrupt themselves: the MMC3's IRQ, clocked by the
/// rise of A12 as $2007 moves the PPU's address from $0FFF to $1000, and NMIs, as $2000 enables
/// them while the vblank flag is set. An access in an instruction's last cycle lets the next
/// instruction run first; the dummy read of an indexed mode comes a cycle earlier, and the
/// interrupt right after its instruction.
#[test]
fn accesses_of_compiled_code_raise_interrupts() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0xA2, 0xFF, 0x9A,           // E000 SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // E004 LDA #$40 STA $4017 ; no frame IRQ
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // E009 BIT $2002 BPL E009
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // E00E BIT $2002 BPL E00E
        0xA9, 0x00, 0x8D, 0x00, 0xC0,     // E013 LDA #0 STA $C000   ; an IRQ at every rise
        0x8D, 0x01, 0xC0, 0x8D, 0x01, 0xE0, // E018 STA $C001 STA $E001 ; reload, enable
        0xA0, 0x00, 0xA2, 0x08, 0x58,     // E01E LDY #0 LDX #8 CLI
        0x20, 0x5C, 0xE0,                 // E023 JSR E05C           ; address $0FFF
        0xBD, 0xFF, 0x20,                 // E026 LDA $20FF,X        ; $2007, then its mirror
        0xE6, 0x10, 0xE6, 0x11,           // E029 INC $10 INC $11
        0x20, 0x5C, 0xE0,                 // E02D JSR E05C
        0x9D, 0xFF, 0x20,                 // E030 STA $20FF,X
        0xE6, 0x10, 0xE6, 0x11,           // E033 INC $10 INC $11
        0x20, 0x5C, 0xE0,                 // E037 JSR E05C
        0x8D, 0x07, 0x20,                 // E03A STA $2007
        0xE6, 0x12, 0xE6, 0x13,           // E03D INC $12 INC $13
        0x20, 0x5C, 0xE0,                 // E041 JSR E05C
        0xAD, 0x07, 0x20,                 // E044 LDA $2007
        0xE6, 0x12, 0xE6, 0x13,           // E047 INC $12 INC $13
        0xA9, 0x00, 0x8D, 0x00, 0x20,     // E04B LDA #0 STA $2000
        0xA9, 0x80, 0x8D, 0x00, 0x20,     // E050 LDA #$80 STA $2000 ; an NMI if in vblank
        0xE6, 0x14, 0xE6, 0x15,           // E055 INC $14 INC $15
        0x4C, 0x23, 0xE0,                 // E059 JMP E023
        0xA9, 0x0F, 0x8D, 0x06, 0x20,     // E05C LDA #$0F STA $2006
        0xA9, 0xFF, 0x8D, 0x06, 0x20,     // E061 LDA #$FF STA $2006
        0x60,                             // E066 RTS
        0xBA, 0xBD, 0x02, 0x01,           // E067 IRQ: TSX LDA $0102,X ; return address low
        0x99, 0x00, 0x03, 0xC8,           // E06B STA $0300,Y INY
        0x8D, 0x00, 0xE0, 0x8D, 0x01, 0xE0, // E06F STA $E000 STA $E001 ; acknowledge, enable
        0xA2, 0x08, 0x40,                 // E075 LDX #8 RTI
        0xE6, 0x16, 0x40,                 // E078 NMI: INC $16 RTI
    ];
    let mut prg = vec![0xEA; 0x8000];
    prg[0x6000..][..code.len()].copy_from_slice(&code);
    prg[0x7FFA..].copy_from_slice(&[0x78, 0xE0, 0x00, 0xE0, 0x67, 0xE0]);
    let cart = mmc3_cart(&prg);
    lockstep_by_steps(&cart, 6, "accesses that raise interrupts");
    // The program does what it says.
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..6 {
        nes.run_frame();
    }
    let returns: std::collections::BTreeSet<u8> = (0..256).map(|i| nes.bus.peek(0x0300 + i)).collect();
    assert_eq!(returns.into_iter().collect::<Vec<_>>(), [0x29, 0x33, 0x3F, 0x49]);
    let nmis = nes.bus.peek(0x16);
    assert!(nmis > 20, "{nmis} NMIs: some of a vblank's own");
}

/// OAM DMAs that compiled code starts back to back, so that nearly all of the console's events
/// come during one, with those of the DMC's fetches: compiled code goes on after them, but at the
/// frame's end, which it may not run past, whether an NMI comes with it or not.
#[test]
fn oam_dma_from_compiled_code_runs_through_events() {
    if !Jit::supported() {
        return;
    }
    for ctrl in [0x00, 0x80] {
        let mut prg = vec![0xEA; 0x8000];
        #[rustfmt::skip]
    let code = [
        0x78, 0xA2, 0xFF, 0x9A,           // 8000 SEI LDX #$FF TXS
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // 8004 BIT $2002 BPL 8004
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // 8009 BIT $2002 BPL 8009
        0xA9, 0x4F, 0x8D, 0x10, 0x40,     // 800E LDA #$4F STA $4010 ; DMC: fastest, looping
        0x8D, 0x13, 0x40,                 // 8013 STA $4013
        0xA9, 0x10, 0x8D, 0x15, 0x40,     // 8016 LDA #$10 STA $4015
        0xA9, ctrl, 0x8D, 0x00, 0x20,     // 801B LDA #ctrl STA $2000
        0xA9, 0x1E, 0x8D, 0x01, 0x20,     // 8020 LDA #$1E STA $2001
        0xE6, 0x10, 0xD0, 0x02, 0xE6, 0x11, // 8025 INC $10 BNE 802B INC $11
        0xA9, 0x02, 0x8D, 0x14, 0x40,     // 802B LDA #2 STA $4014
        0xEE, 0x10, 0x02,                 // 8030 INC $0210          ; in the page it copies
        0x4C, 0x25, 0x80,                 // 8033 JMP 8025
        0xE6, 0x12, 0x40,                 // 8036 NMI: INC $12 RTI
    ];
        prg[..code.len()].copy_from_slice(&code);
        prg[0x7FFA..].copy_from_slice(&[0x36, 0x80, 0x00, 0x80, 0x36, 0x80]);
        let cart = cart_from_prg(&prg);
        let frames = 30;
        let s = lockstep_by_steps(&cart, frames, &format!("OAM DMAs, $2000 = {ctrl:02X}"));
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..frames {
            nes.run_frame();
        }
        let dmas = u16::from_le_bytes([nes.bus.peek(0x10), nes.bus.peek(0x11)]);
        let nmis = nes.bus.peek(0x12);
        assert!(dmas > 1000 && (nmis > 20) == (ctrl != 0), "{dmas} DMAs, {nmis} NMIs");
        if okfc_core::counters::ENABLED {
            assert!(s.compiled_cycles > nes.cycles() * 8 / 10, "compiled code starts nearly all: {s:?}");
        }
    }
}

/// An access that has an event come sooner, before code that runs without another: $4015 starts
/// the DMC, whose fetches stall the CPU every 432 cycles, where no event was due for a frame.
#[test]
fn accesses_of_compiled_code_bring_events_forward() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x8000];
    #[rustfmt::skip]
    let code = [
        0x78, 0xA2, 0xFF, 0x9A,           // 8000 SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // 8004 LDA #$40 STA $4017 ; no frame IRQ
        0xA9, 0x0F, 0x8D, 0x10, 0x40,     // 8009 LDA #$0F STA $4010 ; fastest
        0xA9, 0x01, 0x8D, 0x13, 0x40,     // 800E LDA #1 STA $4013   ; 17 bytes
        0xA9, 0x10, 0x8D, 0x15, 0x40,     // 8013 LDA #$10 STA $4015 ; start
        0x20, 0x28, 0x80,                 // 8018 JSR 8028
        0xA9, 0x00, 0x8D, 0x15, 0x40,     // 801B LDA #0 STA $4015   ; stop
        0x20, 0x28, 0x80,                 // 8020 JSR 8028
        0x4C, 0x13, 0x80,                 // 8023 JMP 8013
        0xEA, 0xEA,                       // 8026
        0xA2, 0x64,                       // 8028 LDX #100
        0xE6, 0x10, 0xCA, 0xD0, 0xFB,     // 802A INC $10 DEX BNE 802A ; 1000 cycles
        0x60,                             // 802F RTS
    ];
    prg[..code.len()].copy_from_slice(&code);
    prg[0x7FFA..].copy_from_slice(&[0x00, 0x80, 0x00, 0x80, 0x00, 0x80]);
    lockstep_by_steps(&cart_from_prg(&prg), 4, "events that accesses bring forward");
}

/// Once reads of $2002 are known to change nothing, compiled code repeats their value: until an
/// access to another of the PPU's registers, which changes the low bits of what $2002 reads, or
/// is the first of two writes, as the write after a read of $2002 is again.
#[test]
fn accesses_of_compiled_code_end_a_known_status() {
    if !Jit::supported() {
        return;
    }
    let mut prg = vec![0xEA; 0x8000];
    #[rustfmt::skip]
    let code = [
        0x78, 0xA2, 0xFF, 0x9A,           // 8000 SEI LDX #$FF TXS
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // 8004 BIT $2002 BPL 8004
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // 8009 BIT $2002 BPL 8009
        0xA9, 0x80, 0x8D, 0x00, 0x20,     // 800E LDA #$80 STA $2000 ; the reads lower the NMI line
        0x20, 0x40, 0x80,                 // 8013 JSR 8040
        0xA5, 0x10, 0x8D, 0x03, 0x20,     // 8016 LDA $10 STA $2003
        0xAD, 0x02, 0x20,                 // 801B LDA $2002
        0x45, 0x11, 0x0A, 0x65, 0x11, 0x85, 0x11, // 801E EOR $11 ASL A ADC $11 STA $11
        0x20, 0x40, 0x80,                 // 8025 JSR 8040
        0x8D, 0x05, 0x20,                 // 8028 STA $2005          ; the first of two
        0x2C, 0x02, 0x20,                 // 802B BIT $2002
        0x8D, 0x05, 0x20,                 // 802E STA $2005          ; the first again
        0x4C, 0x13, 0x80,                 // 8031 JMP 8013
        0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, // 8034
        0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, // 803A
        0xA2, 0x04,                       // 8040 LDX #4
        0xAD, 0x02, 0x20,                 // 8042 LDA $2002
        0x65, 0x12, 0x85, 0x12,           // 8045 ADC $12 STA $12
        0xE6, 0x10, 0xCA, 0xD0, 0xF4,     // 8049 INC $10 DEX BNE 8042
        0xA5, 0x10, 0x60,                 // 804E LDA $10 RTS
        0xE6, 0x13, 0x40,                 // 8051 NMI: INC $13 RTI
    ];
    prg[..code.len()].copy_from_slice(&code);
    prg[0x7FFA..].copy_from_slice(&[0x51, 0x80, 0x00, 0x80, 0x51, 0x80]);
    let s = lockstep_by_steps(&cart_from_prg(&prg), 4, "a known status and accesses");
    assert!(s.dispatches < 200, "compiled code goes on after the reads: {s:?}");
}

/// Reads whose value shows what the bus carried before: open bus after the operand's high byte or
/// a dummy read, the bits that the controller ports and $4015 leave to it, and the PPU's
/// registers read by the dummy read of an indexed mode; and writes in consecutive instructions
/// to the MMC1's serial port, which ignores those of consecutive cycles.
#[test]
fn accesses_of_compiled_code_see_the_bus_as_it_was() {
    if !Jit::supported() {
        return;
    }
    let reads: [[u8; 3]; 12] = [
        [0xAD, 0x00, 0x50], // LDA $5000
        [0xBD, 0x00, 0x50], // LDA $5000,X
        [0xBD, 0x01, 0x40], // LDA $4001,X
        [0xBD, 0xFF, 0x3F], // LDA $3FFF,X: $3F00, a mirror of $2000, then $4000
        [0xBD, 0xF7, 0x3F], // LDA $3FF7,X: the mirror of $2000 again, no page crossed
        [0xBD, 0xFF, 0x5F], // LDA $5FFF,X: $5F00, then $6000
        [0xAD, 0x16, 0x40], // LDA $4016
        [0xBD, 0x16, 0x40], // LDA $4016,X
        [0xAD, 0x15, 0x40], // LDA $4015
        [0xBD, 0xFF, 0x20], // LDA $20FF,X: $2000, then $2100
        [0xBD, 0x06, 0x20], // LDA $2006,X
        [0xBC, 0xFF, 0x40], // LDY $40FF,X: $4000, then $4100
    ];
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x20, 0x8D, 0x06, 0x20,     // LDA #$20 STA $2006
        0xA9, 0x00, 0x8D, 0x06, 0x20,     // LDA #$00 STA $2006
    ];
    let start = code.len() as u8;
    // The serial port of the register at $E000 takes $00, a bit at a time: the bank stays.
    code.extend([0xA9, 0x00]);
    code.extend([0x8D, 0x00, 0xE0].repeat(5)); // STA $E000
    code.extend([0xA5, 0x40, 0x8D, 0x03, 0x20]); // LDA $40 STA $2003 ; what the PPU's bus holds
    for (i, read) in reads.iter().enumerate() {
        code.extend([0xA2, 0x01]); // LDX #1
        code.extend(read);
        code.extend([0x85, 0x10 + 2 * i as u8, 0x84, 0x11 + 2 * i as u8]); // STA $10+2i STY $11+2i
    }
    code.extend([0xE6, 0x40, 0x4C, start, 0xC0]); // INC $40 JMP start
    let mut prg = vec![0xEA; 0x10000];
    prg[0xC000..][..code.len()].copy_from_slice(&code);
    prg[0xFFFA..].copy_from_slice(&[0x00, 0xC0, 0x00, 0xC0, 0x00, 0xC0]);
    let s = lockstep_by_steps(&mmc1_cart(&prg, false, false), 4, "the bus before accesses");
    assert!(s.interpreted < 200, "compiled code does them: {s:?}");
}

/// Loops that poll $2002 for vblank and for sprite 0, which the JIT skips while they change
/// nothing but the time: with NMIs off and on (an NMI may then come in during a poll), through
/// a mirror, from a state where the first read clears the vblank flag, and one that counts
/// in Y and so never settles.
#[test]
fn polling_loops_are_skipped_exactly() {
    if !Jit::supported() {
        return;
    }
    for ctrl in [0x00, 0x80] {
        let mut prg = vec![0xEA; 0x8000];
        #[rustfmt::skip]
        let code = [
            0x78, 0xD8, 0xA2, 0xFF, 0x9A,     // 8000 SEI CLD LDX #$FF TXS
            0x2C, 0x02, 0x20,                 // 8005 BIT $2002
            0x2C, 0x02, 0x20, 0x10, 0xFB,     // 8008 BIT $2002 BPL 8008
            0x2C, 0x02, 0x20, 0x10, 0xFB,     // 800D BIT $2002 BPL 800D
            0xA9, 0x00, 0x8D, 0x03, 0x20,     // 8012 LDA #0 STA $2003
            0xA9, 0x40, 0x8D, 0x04, 0x20,     // 8017 sprite 0: Y $40
            0xA9, 0x01, 0x8D, 0x04, 0x20,     // 801C tile 1
            0xA9, 0x00, 0x8D, 0x04, 0x20,     // 8021 attributes 0
            0xA9, 0x80, 0x8D, 0x04, 0x20,     // 8026 X $80
            0xA9, 0x1E, 0x8D, 0x01, 0x20,     // 802B LDA #$1E STA $2001
            0xA9, ctrl, 0x8D, 0x00, 0x20,     // 8030 LDA #ctrl STA $2000
            0xAD, 0x02, 0x20, 0x29, 0x40,     // 8035 LDA $2002 AND #$40
            0xD0, 0xF9,                       // 803A BNE 8035      ; until sprite 0 clears
            0xAD, 0x02, 0x20, 0x29, 0x40,     // 803C LDA $2002 AND #$40
            0xF0, 0xF9,                       // 8041 BEQ 803C      ; until it hits
            0xE6, 0x10, 0xA5, 0x10,           // 8043 INC $10 LDA $10
            0x29, 0x03, 0xD0, 0x08,           // 8047 AND #3 BNE 8053
            0xAE, 0xFA, 0x3F, 0x10, 0xFB,     // 804B LDX $3FFA BPL 804B
            0x4C, 0x35, 0x80,                 // 8050 JMP 8035
            0xAD, 0x02, 0x20, 0xC8,           // 8053 LDA $2002 INY
            0x10, 0xFA,                       // 8057 BPL 8053
            0x4C, 0x35, 0x80,                 // 8059 JMP 8035
            0xEA, 0xEA, 0xEA, 0xEA,           // 805C
            0xE6, 0x11, 0x40,                 // 8060 NMI: INC $11 RTI
        ];
        prg[..code.len()].copy_from_slice(&code);
        prg[0x7FFA..].copy_from_slice(&[0x60, 0x80, 0x00, 0x80, 0x60, 0x80]);
        let cart = cart_from_prg(&prg);
        let what = format!("polling loops, $2000 = {ctrl:02X}");
        let s = lockstep(&cart, 20, |_| 0, &what);
        // Most of the time goes to polling.
        assert!(s.skipped_insns > 10 * (s.interpreted + s.compiled_insns), "{what}: {s:?}");
        let mut nes = Nes::new(&cart).unwrap();
        let mut jit = Jit::new(CHAINED).unwrap();
        for _ in 0..20 {
            jit.run_frame(&mut nes);
        }
        assert!(nes.bus.peek(0x10) > 10, "{what}: sprite 0 should hit every frame");
    }
}

/// Loops that poll $2002 more than once in an iteration and may leave it at each read, which the JIT
/// skips up to the last read that sees what the one before it saw: the way that each wait ends tells
/// which read saw the change first, and the delay before it moves the reads against the change. The
/// second program waits in a loop that goes back to its start halfway, without the instructions after
/// that. The third polls in one whose way out leads back to its start within as many instructions as
/// the loop has, counting on the way: nothing of that may be skipped.
#[test]
fn polling_loops_of_several_reads_are_skipped_exactly() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let waits: &[u8] = &[
        0x2C, 0x02, 0x20, 0x70, 0xFB,     // 8035 BIT $2002 BVS 8035
        0x2C, 0x02, 0x20, 0x70, 0xF6,     // 803A BIT $2002 BVS 8035 ; until sprite 0 clears
        0xA6, 0x10, 0xCA, 0xD0, 0xFD,     // 803F LDX $10 DEX BNE 8041
        0xAD, 0x02, 0x20, 0x0A,           // 8044 LDA $2002 ASL A
        0x30, 0x0B,                       // 8048 BMI 8055      ; the first read sees the hit
        0xAD, 0xFA, 0x3F, 0x0A,           // 804A LDA $3FFA ASL A
        0x10, 0xF4,                       // 804E BPL 8044
        0xE6, 0x12, 0x4C, 0x57, 0x80,     // 8050 INC $12 JMP 8057 ; the second does
        0xE6, 0x13,                       // 8055 INC $13
        0xE6, 0x10,                       // 8057 INC $10
        0xAD, 0x02, 0x20, 0x30, 0xFB,     // 8059 LDA $2002 BMI 8059
        0xAD, 0x02, 0x20, 0x10, 0xF6,     // 805E LDA $2002 BPL 8059 ; until the second sees vblank
        0x4C, 0x35, 0x80,                 // 8063 JMP 8035
    ];
    #[rustfmt::skip]
    let goes_back: &[u8] = &[
        0x2C, 0x02, 0x20, 0x70, 0xFB,     // 8035 BIT $2002 BVS 8035 ; until sprite 0 clears
        0xA6, 0x10, 0xCA, 0xD0, 0xFD,     // 803A LDX $10 DEX BNE 803C
        0xA9, 0x01, 0x85, 0x15,           // 803F LDA #1 STA $15
        0x2C, 0x02, 0x20, 0x50, 0xFB,     // 8043 BIT $2002 BVC 8043 ; until it hits
        0xA5, 0x15, 0xF0, 0xF7,           // 8048 LDA $15 BEQ 8043
        0xE6, 0x12, 0xE6, 0x10,           // 804C INC $12 INC $10
        0xAD, 0x02, 0x20, 0x10, 0xFB,     // 8050 LDA $2002 BPL 8050
        0x4C, 0x35, 0x80,                 // 8055 JMP 8035
    ];
    #[rustfmt::skip]
    let comes_back: &[u8] = &[
        0x2C, 0x02, 0x20, 0x70, 0x07,     // 8035 BIT $2002 BVS 8041
        0x2C, 0x02, 0x20, 0xEA, 0xEA,     // 803A BIT $2002 NOP NOP
        0x50, 0xF4,                       // 803F BVC 8035
        0xE6, 0x14, 0xA9, 0x00,           // 8041 INC $14 LDA #0
        0x4C, 0x35, 0x80,                 // 8045 JMP 8035
    ];
    // With the frames to run, the least instructions to be skipped in them, and what has to count.
    let programs: [(&[u8], u64, u64, &[u16]); 3] =
        [(waits, 60, 200_000, &[0x12, 0x13]), (goes_back, 40, 100_000, &[0x12]), (comes_back, 8, 8_000, &[])];
    let runs: Vec<_> = programs.iter().flat_map(|program| [(0x00, program), (0x80, program)]).collect();
    ok_test::each(&runs, |&(ctrl, &(program, frames, skipped, counters))| {
        let mut prg = vec![0xEA; 0x8000];
        #[rustfmt::skip]
        let start = [
            0x78, 0xD8, 0xA2, 0xFF, 0x9A,     // 8000 SEI CLD LDX #$FF TXS
            0x2C, 0x02, 0x20,                 // 8005 BIT $2002
            0x2C, 0x02, 0x20, 0x10, 0xFB,     // 8008 BIT $2002 BPL 8008
            0x2C, 0x02, 0x20, 0x10, 0xFB,     // 800D BIT $2002 BPL 800D
            0xA9, 0x00, 0x8D, 0x03, 0x20,     // 8012 LDA #0 STA $2003
            0xA9, 0x40, 0x8D, 0x04, 0x20,     // 8017 sprite 0: Y $40
            0xA9, 0x01, 0x8D, 0x04, 0x20,     // 801C tile 1
            0xA9, 0x00, 0x8D, 0x04, 0x20,     // 8021 attributes 0
            0xA9, 0x80, 0x8D, 0x04, 0x20,     // 8026 X $80
            0xA9, 0x1E, 0x8D, 0x01, 0x20,     // 802B LDA #$1E STA $2001
            0xA9, ctrl, 0x8D, 0x00, 0x20,     // 8030 LDA #ctrl STA $2000
        ];
        prg[..start.len()].copy_from_slice(&start);
        prg[start.len()..][..program.len()].copy_from_slice(program);
        prg[0x70..0x73].copy_from_slice(&[0xE6, 0x11, 0x40]); // 8070 NMI: INC $11 RTI
        prg[0x7FFA..].copy_from_slice(&[0x70, 0x80, 0x00, 0x80, 0x70, 0x80]);
        let cart = cart_from_prg(&prg);
        let what = format!("polling loops of several reads, $2000 = {ctrl:02X}, {program:02X?}");
        let s = lockstep(&cart, frames, |_| 0, &what);
        assert!(s.skipped_insns > skipped, "{what}: {s:?}");
        let (mut reference, mut nes) = (Nes::new(&cart).unwrap(), Nes::new(&cart).unwrap());
        let mut jit = Jit::new(UNCHAINED).unwrap();
        for frame in 0..frames {
            if let Err(e) = lockstep::run_frame_compared(&mut reference, &mut nes, &mut jit) {
                panic!("{what}, step by step: frame {frame}: {e}");
            }
        }
        for &counter in counters {
            assert!(nes.bus.peek(counter) > 5, "{what}: ${counter:02X} counted {}", nes.bus.peek(counter));
        }
    });
}

/// A loop that waits for sprite 0 while it counts down a 16-bit timeout in RAM, which the JIT
/// cannot skip: once a read of $2002 has changed nothing, compiled code repeats it until the
/// flag may change. Through a mirror, with NMIs off and on, and with timeouts that run out
/// before the hit in some frames.
#[test]
fn polling_loops_that_count_run_compiled() {
    if !Jit::supported() {
        return;
    }
    for ctrl in [0x00, 0x80] {
        let mut prg = vec![0xEA; 0x8000];
        #[rustfmt::skip]
        let code = [
            0x78, 0xD8, 0xA2, 0xFF, 0x9A,     // 8000 SEI CLD LDX #$FF TXS
            0x2C, 0x02, 0x20,                 // 8005 BIT $2002
            0x2C, 0x02, 0x20, 0x10, 0xFB,     // 8008 BIT $2002 BPL 8008
            0x2C, 0x02, 0x20, 0x10, 0xFB,     // 800D BIT $2002 BPL 800D
            0xA9, 0x00, 0x8D, 0x03, 0x20,     // 8012 LDA #0 STA $2003
            0xA9, 0x40, 0x8D, 0x04, 0x20,     // 8017 sprite 0: Y $40
            0xA9, 0x01, 0x8D, 0x04, 0x20,     // 801C tile 1
            0xA9, 0x00, 0x8D, 0x04, 0x20,     // 8021 attributes 0
            0xA9, 0x80, 0x8D, 0x04, 0x20,     // 8026 X $80
            0xA9, 0x1E, 0x8D, 0x01, 0x20,     // 802B LDA #$1E STA $2001
            0xA9, ctrl, 0x8D, 0x00, 0x20,     // 8030 LDA #ctrl STA $2000
            0xAD, 0x02, 0x20, 0x29, 0x40,     // 8035 LDA $2002 AND #$40
            0xD0, 0xF9,                       // 803A BNE 8035      ; until sprite 0 clears
            0xA5, 0x10, 0x29, 0x03, 0x85, 0x13, // 803C LDA $10 AND #3 STA $13
            0xA9, 0x00, 0x85, 0x12,           // 8042 LDA #0 STA $12 ; timeout $13 * 256
            0xC6, 0x12, 0xD0, 0x04,           // 8046 DEC $12 BNE 804E
            0xC6, 0x13, 0xF0, 0x0A,           // 804A DEC $13 BEQ 8058
            0x2C, 0xFA, 0x3F, 0x50, 0xF3,     // 804E BIT $3FFA BVC 8046 ; until it hits
            0xE6, 0x10, 0x4C, 0x35, 0x80,     // 8053 INC $10 JMP 8035
            0xE6, 0x14, 0xE6, 0x10,           // 8058 INC $14 INC $10 ; timed out
            0x4C, 0x35, 0x80,                 // 805C JMP 8035
            0xEA,                             // 805F
            0xE6, 0x11, 0x40,                 // 8060 NMI: INC $11 RTI
        ];
        prg[..code.len()].copy_from_slice(&code);
        prg[0x7FFA..].copy_from_slice(&[0x60, 0x80, 0x00, 0x80, 0x60, 0x80]);
        let cart = cart_from_prg(&prg);
        let what = format!("counting polling loop, $2000 = {ctrl:02X}");
        let s = lockstep(&cart, 20, |_| 0, &what);
        // Each wait takes hundreds of reads, and compiled code does nearly all of them.
        assert!(s.interpreted < 2000, "{what}: {s:?}");
        // Compared after every step, as `ok-emu lockstep` does to find where the engines part:
        // steps go on through the reads that compiled code repeats.
        let (mut reference, mut nes) = (Nes::new(&cart).unwrap(), Nes::new(&cart).unwrap());
        let mut jit = Jit::new(UNCHAINED).unwrap();
        for frame in 0..20 {
            if let Err(e) = lockstep::run_frame_compared(&mut reference, &mut nes, &mut jit) {
                panic!("{what}, step by step: frame {frame}: {e}");
            }
        }
        assert!(jit.stats().interpreted < 2000, "{what}, step by step: {:?}", jit.stats());
        let (loops, timeouts) = (nes.bus.peek(0x10), nes.bus.peek(0x14));
        assert!(timeouts > 0 && loops - timeouts > 10, "{what}: {loops} waits, {timeouts} timed out");
    }
}

/// Loops that add up a number while they wait for an interrupt, with any number of iterations before
/// the next event, and most often one at which the way that compiled code skips them changes: it
/// leaves the CPU and RAM as the interpreter does after running each of them.
#[test]
fn sums_of_loops_that_wait_are_exact() {
    if !Jit::supported() {
        return;
    }
    // The sum is at $10, what is added to it at $11, and another counter at $12. The instructions
    // and cycles of an iteration are with the JMP back.
    let loops: &[(&[u8], u64, u64)] = &[
        (&[0xA5, 0x11, 0x65, 0x10, 0x85, 0x10], 4, 12), // LDA $11 ADC $10 STA $10
        (&[0xE6, 0x12, 0xA5, 0x10, 0x65, 0x11, 0x85, 0x10], 5, 17), // INC $12 LDA $10 ADC $11 STA $10
        (&[0xA5, 0x11, 0x18, 0x65, 0x10, 0x85, 0x10], 5, 14), // LDA $11 CLC ADC $10 STA $10
        (&[0x18, 0xA5, 0x10, 0x65, 0x11, 0x85, 0x10], 5, 14), // CLC LDA $10 ADC $11 STA $10
        (&[0xE6, 0x10, 0x18, 0xA5, 0x10, 0x65, 0x11, 0x85, 0x10], 6, 19), // INC $10 CLC LDA $10 ADC $11 STA $10
        (&[0x18, 0xCE, 0x10, 0x08, 0xA5, 0x11, 0x65, 0x10, 0x85, 0x10], 6, 20), // CLC DEC $0810 LDA $11 ADC $10 STA $10
    ];
    let mut prg = vec![0xEA; 0x8000];
    // SEI, LDA #$40 STA $4017: no frame IRQs. JMP $8006.
    prg[..9].copy_from_slice(&[0x78, 0xA9, 0x40, 0x8D, 0x17, 0x40, 0x4C, 0x06, 0x80]);
    for (at, (code, ..)) in (0x100..).step_by(0x100).zip(loops) {
        prg[at..][..code.len()].copy_from_slice(code);
        prg[at + code.len()..][..3].copy_from_slice(&[0x4C, 0x00, 0x80 + (at >> 8) as u8]);
    }
    prg[0x7FFC..][..2].copy_from_slice(&[0x00, 0x80]);
    let cart = cart_from_prg(&prg);
    let (mut reference, mut nes) = (Nes::new(&cart).unwrap(), Nes::new(&cart).unwrap());
    let mut jit = Jit::new(CHAINED).unwrap();
    for _ in 0..2 {
        reference.run_frame();
        nes.run_frame();
    }
    let mut random = 1u32;
    let mut next = |n: usize| {
        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (random >> 16) as usize % n
    };
    for case in 0..6000 {
        let i = next(loops.len());
        let (code, insns, period) = loops[i];
        // The iterations to skip, once one has run, and the cycles left over after them.
        let skipped = match next(4) {
            0 => next(4),
            1 => 254 + next(4),
            2 => 509 + next(4),
            _ => next(700),
        } as u64;
        let time = 1 + (skipped + 1) * period + next(period as usize) as u64;
        // The sum 0 or $FF and the term $80 or $7F make V another in the first addition than 255 later.
        let mut byte = || [0x00, 0x7F, 0x80, 0xFF, next(256) as u8][next(5)];
        let (ram, a) = ([byte(), byte(), byte()], byte());
        let flags = [0x00, 0x01, 0x40, 0x41][next(4)]; // C and V
        for console in [&mut reference, &mut nes] {
            while console.bus.next_event_cycle() < console.cycles() + time {
                console.cpu.pc = 0x8006;
                console.bus.resume_at(console.bus.next_event_cycle() - 1, 0);
                console.step();
            }
            (console.cpu.pc, console.cpu.a, console.cpu.p) =
                (0x8100 + 0x100 * i as u16, a, console.cpu.p & !0x41 | flags);
            for (at, value) in (0x10..).zip(ram) {
                console.bus.arena.poke(at, value);
            }
            console.bus.resume_at(console.bus.next_event_cycle() - time, 0);
        }
        let before = jit.stats().skipped_insns;
        jit.step(&mut nes);
        let what = format!("case {case}: {code:02X?}, RAM {ram:02X?}, C and V {flags:02X}, {skipped} skipped");
        assert_eq!(jit.stats().skipped_insns - before, skipped * insns, "{what}");
        while reference.cycles() < nes.cycles() {
            reference.step();
        }
        let state = |console: &Nes| {
            let ram: Vec<u8> = (0x10..0x13).map(|at| console.bus.peek(at)).collect();
            (console.cycles(), console.cpu, console.bus.open_bus, ram)
        };
        assert_eq!(state(&nes), state(&reference), "{what}");
    }
}

/// Random loops that wait for an interrupt, some counting or adding up a number meanwhile, whose
/// iterations compiled code skips, and some that do more: up to five instructions and a branch or
/// JMP back, in ROM or in RAM, with every other branch across a page. NMIs, and in some programs the
/// APU's frame IRQs and the DMC's DMAs, come in between. The NMI handler changes what the loops read
/// and count, and has every other NMI return to the next loop.
#[test]
fn loops_that_wait_are_skipped_exactly() {
    if !Jit::supported() {
        return;
    }
    const LOOPS: u16 = 12;
    let seeds: Vec<u32> = (1..=96).collect();
    let stats = ok_test::each(&seeds, |&seed| {
        let mut random = seed.wrapping_mul(0x9E37_79B9);
        let mut next = |n: usize| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            (random >> 8) as usize % n
        };
        let mut prg: Vec<u8> = (0..0x8000).map(|_| next(256) as u8).collect();
        let starts: Vec<u16> = (0..LOOPS).map(|i| 0x8100 + 0x200 * i + [0, 0xF7][next(2)] + next(6) as u16).collect();
        for (i, &start) in starts.iter().enumerate() {
            let in_ram = next(4) == 0;
            let mut body = Vec::new();
            let adds_up = next(6) == 0;
            if adds_up {
                let [sum, term, other] = [0; 3].map(|_| 0x10 + next(8) as u8);
                if next(2) == 0 {
                    body.extend([[0xE6, 0xC6][next(2)], [sum, other][next(2)]]); // INC or DEC
                }
                if next(2) == 0 {
                    body.push(0x18); // CLC
                }
                body.extend([[0xA5, sum, 0x65, term], [0xA5, term, 0x65, sum]][next(2)]); // LDA ADC
                body.extend([0x85, sum]); // STA
            }
            let others = if adds_up { 0 } else { next(6) };
            for _ in 0..others {
                let (zp, imm) = (0x10 + next(8) as u8, next(256) as u8);
                let insns: &[&[u8]] = &[
                    &[0xA5, zp],           // LDA
                    &[0xA6, zp],           // LDX
                    &[0xA4, zp],           // LDY
                    &[0xC5, zp],           // CMP
                    &[0xE4, zp],           // CPX
                    &[0xC4, zp],           // CPY
                    &[0x24, zp],           // BIT
                    &[0x25, zp],           // AND
                    &[0x05, zp],           // ORA
                    &[0x45, zp],           // EOR
                    &[0xA9, imm],          // LDA #
                    &[0x29, imm],          // AND #
                    &[0xC9, imm],          // CMP #
                    &[0xB5, zp],           // LDA zp,X
                    &[0xB6, zp],           // LDX zp,Y
                    &[0xA1, zp],           // LDA (zp,X)
                    &[0xAD, zp, 0x08],     // LDA of a mirror
                    &[0xAD, zp & 7, 0x60], // LDA of PRG-RAM
                    &[0xE6, zp],           // INC
                    &[0xC6, zp],           // DEC
                    &[0xEE, zp, 0x08],     // INC of a mirror
                    // Those below never settle, write memory, take longer at some addresses, or read registers.
                    &[0xE8],               // INX
                    &[0x65, zp],           // ADC
                    &[0x0A],               // ASL A
                    &[0x38],               // SEC
                    &[0xEE, zp & 7, 0x60], // INC of PRG-RAM
                    &[0x85, zp],           // STA
                    &[0xBD, 0xF0, 0x02],   // LDA $02F0,X
                    &[0xB1, zp],           // LDA (zp),Y
                    &[0xAD, 0x02, 0x20],   // LDA $2002
                    &[0xAD, 0x15, 0x40],   // LDA $4015
                ];
                // Three in four loops only have those that read memory or count.
                let insn = insns[next(if i % 4 == 0 { insns.len() } else { 21 })];
                body.extend(insn);
            }
            let address = if in_ram { 0x0600 } else { start };
            if adds_up || next(4) == 0 {
                body.push(0x4C); // JMP
                body.extend(address.to_le_bytes());
            } else {
                body.push(0x10 + 0x20 * next(8) as u8); // one of the branches
                body.push((body.len() as u8 + 1).wrapping_neg());
            }
            body.push(0x4C);
            body.extend(starts[(i + 1) % starts.len()].to_le_bytes());
            if in_ram {
                let copy = (0x00..).zip(&body).flat_map(|(at, &b)| [0xA9, b, 0x8D, at, 0x06]); // LDA # STA $0600+at
                body = copy.chain([0x4C, 0x00, 0x06]).collect();
            }
            prg[usize::from(start) - 0x8000..][..body.len()].copy_from_slice(&body);
            prg[0x7800 + i] = start as u8;
            prg[0x7840 + i] = (start >> 8) as u8;
        }
        let [lo, hi] = starts[0].to_le_bytes();
        #[rustfmt::skip]
        let reset = [
            0x78, 0xD8, 0xA2, 0xFF, 0x9A,     // SEI CLD LDX #$FF TXS
            0xA9, [0x40, 0x00][next(2)],      // frame IRQs off or on
            0x8D, 0x17, 0x40,                 // STA $4017
            0xA9, 0x4F, 0x8D, 0x10, 0x40,     // the DMC at its fastest, looping
            0xA9, [0x00, 0x10][next(2)],      // off or on
            0x8D, 0x15, 0x40,                 // STA $4015
            0xA9, [0x00, 0x1E][next(2)],      // rendering off or on
            0x8D, 0x01, 0x20,                 // STA $2001
            0xA9, 0x80, 0x8D, 0x00, 0x20,     // NMIs on
            [0xEA, 0x58][next(2)],            // NOP or CLI
            0x4C, lo, hi,                     // JMP to the first loop
        ];
        #[rustfmt::skip]
        let nmi = [
            0x48, 0x8A, 0x48, 0x98, 0x48,     // PHA TXA PHA TYA PHA
            0xE6, 0x20, 0xA5, 0x20, 0xA8,     // INC $20 LDA $20 TAY
            0x29, 0x07, 0xAA,                 // AND #7 TAX
            0xB9, 0x00, 0xF9, 0x95, 0x10,     // LDA $F900,Y STA $10,X
            0x9D, 0x00, 0x60,                 // STA $6000,X
            0x98, 0x4A, 0xB0, 0x18,           // TYA LSR A BCS done
            0xA4, 0x21, 0xC8,                 // LDY $21 INY
            0xC0, LOOPS as u8, 0x90, 0x02,    // CPY #LOOPS BCC +2
            0xA0, 0x00, 0x84, 0x21,           // LDY #0 STY $21
            0xBA, 0xB9, 0x00, 0xF8,           // TSX LDA $F800,Y
            0x9D, 0x05, 0x01,                 // STA $0105,X
            0xB9, 0x40, 0xF8,                 // LDA $F840,Y
            0x9D, 0x06, 0x01,                 // STA $0106,X
            0x68, 0xA8, 0x68, 0xAA, 0x68,     // done: PLA TAY PLA TAX PLA
            0x40,                             // RTI
        ];
        let irq = [0x48, 0xAD, 0x15, 0x40, 0xE6, 0x13, 0x68, 0x40]; // PHA LDA $4015 INC $13 PLA RTI
        for (at, code) in [(0x7000, &reset[..]), (0x7100, &nmi), (0x7200, &irq)] {
            prg[at..][..code.len()].copy_from_slice(code);
        }
        prg[0x7FFA..].copy_from_slice(&[0x00, 0xF1, 0x00, 0xF0, 0x00, 0xF2]);
        let cart = cart_from_prg(&prg);
        let what = format!("loops that wait, seed {seed}");
        let s = lockstep(&cart, 30, |_| 0, &what);
        if seed % 8 == 0 {
            lockstep_by_steps(&cart, 6, &what);
        }
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..30 {
            nes.run_frame();
        }
        assert!(nes.bus.peek(0x20) > 25 && nes.bus.peek(0x21) > 0, "{what}: the NMI handler has to go on");
        if okfc_core::counters::ENABLED {
            // An instruction takes at least 2 cycles.
            let interpreted = nes.cycles() - s.compiled_cycles - s.skipped_cycles;
            assert!(s.skipped_cycles >= 2 * s.skipped_insns && interpreted >= 2 * s.interpreted, "{what}: {s:?}");
        }
        s
    });
    let sum = |f: fn(&okfc_jit::JitStats) -> u64| stats.iter().map(f).sum::<u64>();
    let (skipped, interpreted) = (sum(|s| s.skipped_insns), sum(|s| s.interpreted));
    eprintln!("skipped {skipped}, interpreted {interpreted}, compiled {}", sum(|s| s.compiled_insns));
    assert!(skipped > 10_000_000, "{skipped} skipped, {interpreted} interpreted");
}

/// Random loops that write to $2007 and count, two thirds of which write one value, so that compiled
/// code has the bus do many of their iterations at once: every pair of a register to write and one to
/// count in, up or down, some with a branch across a page; from any address of the PPU's, some just
/// before $1000 or the palette; by 1 or 32; with rendering off, and now and then on. The code after a
/// loop adds the registers and flags that it left to sums in RAM. NMIs come in between, and the DMC's
/// DMAs or the IRQs of a board that A12 clocks, which the loops' own writes raise.
#[test]
fn loops_that_fill_vram_are_exact() {
    if !Jit::supported() {
        return;
    }
    // The registers that acknowledge a board's IRQ and enable it, at every rise of A12, if it has one.
    type Board = (&'static str, fn(&[u8]) -> Cartridge, [u16; 2]);
    const BOARDS: [Board; 3] = [
        ("UxROM", |prg| uxrom_cart(prg, 0), [0; 2]),
        ("MMC3", mmc3_cart, [0xE000, 0xE001]),
        ("TC0690", |prg| tc0190_cart(prg, 48), [0xC003, 0xC002]),
    ];
    const LOOPS: usize = 280;
    let programs: Vec<(Board, u32)> = BOARDS.into_iter().flat_map(|b| (1..=6).map(move |seed| (b, seed))).collect();
    let stats = ok_test::each(&programs, |&((board, cart, [acknowledge, enable]), seed)| {
        let mut random = seed.wrapping_mul(0x9E37_79B9);
        let mut next = |n: usize| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            (random >> 8) as usize % n
        };
        let store = |at: u16| [[0x8D].as_slice(), &at.to_le_bytes()].concat(); // STA at
        let load_and_store = |v: u8, at: u16| [vec![0xA9, v], store(at)].concat();
        let irqs = enable != 0;
        // The IRQ's handler: PHA, acknowledge, enable again, INC $13 PLA RTI. The NMI's: INC $14 RTI.
        let mut code = vec![0x48];
        if irqs {
            code.extend([store(acknowledge), store(enable)].concat());
        }
        code.extend([0xE6, 0x13, 0x68, 0x40]);
        let nmi = 0xC000 + code.len() as u16;
        code.extend([0xE6, 0x14, 0x40]);
        let reset = 0xC000 + code.len() as u16;
        code.extend([0x78, 0xA2, 0xFF, 0x9A]); // SEI LDX #$FF TXS
        code.extend(load_and_store(0x40, 0x4017)); // no frame IRQs
        code.extend([0x2C, 0x02, 0x20, 0x10, 0xFB].repeat(2)); // BIT $2002 BPL, twice
        if irqs {
            // The counter reloads with 0, whose complement the TC0690 takes.
            code.extend(load_and_store(if acknowledge == 0xC003 { 0xFF } else { 0 }, 0xC000));
            code.extend([store(0xC001), store(enable), vec![0x58]].concat()); // CLI
        } else {
            // The DMC at its fastest, looping.
            code.extend([load_and_store(0x4F, 0x4010), load_and_store(0x10, 0x4015)].concat());
        }
        let start = 0xC000 + code.len() as u16;
        for _ in 0..LOOPS {
            code.extend(load_and_store([0x00, 0x04, 0x80, 0x84][next(4)], 0x2000));
            code.extend(load_and_store(if next(8) == 0 { 0x1E } else { 0 }, 0x2001));
            code.extend([0x2C, 0x02, 0x20]); // BIT $2002
            code.extend(load_and_store([0x0F, 0x1F, 0x2F, 0x3E, 0x3F, next(0x40) as u8][next(6)], 0x2006));
            code.extend(load_and_store(next(256) as u8, 0x2006));
            let mut count = || [next(256), next(256), next(5)][next(3)] as u8;
            code.extend([0xA2, count(), 0xA0, count()]); // LDX # LDY #
            code.extend([0xA9, next(256) as u8]); // LDA #
            let port = [0x2007, 0x2007, 0x3FFF, 0x2F0F][next(4)];
            let write = [0x8D, 0x8E, 0x8C][next(3)]; // STA, STX or STY
            code.extend([[write].as_slice(), &u16::to_le_bytes(port)].concat());
            code.extend([[0xE8, 0xCA, 0xC8, 0x88][next(4)], 0xD0, 0xFA]); // INX, DEX, INY or DEY, BNE
            code.extend([0x08, 0x68, 0x65, 0x10, 0x85, 0x10]); // PHP PLA ADC $10 STA $10
            code.extend([0x8A, 0x65, 0x11, 0x85, 0x11]); // TXA ADC $11 STA $11
            code.extend([0x98, 0x65, 0x12, 0x85, 0x12]); // TYA ADC $12 STA $12
        }
        code.extend([[0x4C].as_slice(), &start.to_le_bytes()].concat()); // JMP
        let mut prg = vec![0xEA; 0x8000];
        prg[0x4000..][..code.len()].copy_from_slice(&code);
        prg[0x7FFA..].copy_from_slice(&[nmi, reset, 0xC000].map(u16::to_le_bytes).concat());
        let (cart, what) = (cart(&prg), format!("{board}, loops that fill VRAM, seed {seed}"));
        lockstep_by_steps(&cart, 6, &what);
        let s = lockstep(&cart, 24, |_| 0, &what);
        let mut nes = Nes::new(&cart).unwrap();
        let mut counts = [0u32; 2];
        for _ in 0..24 {
            let before = [0x13, 0x14].map(|at| nes.bus.peek(at));
            nes.run_frame();
            for (i, at) in [0x13, 0x14].into_iter().enumerate() {
                counts[i] += u32::from(nes.bus.peek(at).wrapping_sub(before[i]));
            }
        }
        let [irqs_taken, nmis] = counts;
        assert!((irqs_taken > 50) == irqs && nmis > 10, "{what}: {irqs_taken} IRQs, {nmis} NMIs");
        s
    });
    for (stats, (board, ..)) in stats.chunks(6).zip(BOARDS) {
        let sum = |f: fn(&okfc_jit::JitStats) -> u64| stats.iter().map(f).sum::<u64>();
        let (skipped, run) = (sum(|s| s.skipped_insns), sum(|s| s.compiled_insns + s.interpreted));
        eprintln!("{board}: {skipped} instructions skipped, {run} not");
        assert!(skipped > run, "{board}: {skipped} instructions skipped, {run} not");
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, .. ProptestConfig::default() })]

    /// Random programs (JAM opcodes removed so they run longer) must behave identically,
    /// including whatever I/O, interrupts, DMA and self-modifying code they stumble into.
    #[test]
    fn random_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x8000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        let cart = cart_from_prg(&prg);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random program");
    }

    /// Random programs on a 64 KiB UxROM board: stray writes to $8000-$FFFF switch banks
    /// under running code, with and without bus conflicts.
    #[test]
    fn random_uxrom_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xC000u16..0xFFF0,
        conflicts in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        let cart = uxrom_cart(&prg, if conflicts { 2 } else { 0 });
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random UxROM program");
    }

    /// Random programs on a 64 KiB mapper 180 board: stray writes to $8000-$FFFF switch the bank
    /// at $C000, vectors included, under running code, with bus conflicts.
    #[test]
    fn random_uxrom180_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        // Bank 0 shows at $C000 too at power-on.
        prg[0x3FFC] = reset as u8;
        prg[0x3FFD] = (reset >> 8) as u8;
        let cart = uxrom180_cart(&prg);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random mapper 180 program");
    }

    /// Random programs on a 64 KiB mapper 94 board: stray writes to $8000-$FFFF switch banks by
    /// bits 2-3 of the value under running code, with bus conflicts.
    #[test]
    fn random_un1rom_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xC000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        let cart = un1rom_cart(&prg);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random mapper 94 program");
    }

    /// Random programs on a 64 KiB mapper 97 board: stray writes to $8000-$BFFF switch the bank
    /// at $C000, vectors included, and the mirroring, under running code.
    #[test]
    fn random_tam_s1_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        // Bank 0 shows at $C000 at power-on.
        prg[0x3FFC] = reset as u8;
        prg[0x3FFD] = (reset >> 8) as u8;
        let cart = tam_s1_cart(&prg);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random mapper 97 program");
    }

    /// Random programs on a 64 KiB mapper 93 or 89 board: stray writes to $8000-$FFFF switch
    /// banks under running code, and turn the CHR-RAM on and off (mapper 93) or switch the
    /// CHR-ROM bank and the CIRAM page (mapper 89) while the PPU renders, with bus conflicts.
    #[test]
    fn random_sunsoft2_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xC000u16..0xFFF0,
        mapper in prop_oneof![Just(93u8), Just(89)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        let what = format!("random mapper {mapper} program");
        lockstep(&sunsoft2_cart(&prg, mapper), 4, |f| (f as u8).wrapping_mul(37), &what);
    }

    /// Random programs on a 128 KiB AxROM board: stray writes to $8000-$FFFF replace all of the
    /// running code and switch the nametable page while the PPU renders, with and without bus
    /// conflicts.
    #[test]
    fn random_axrom_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0x8000u16..0xFFF0,
        conflicts in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        let cart = axrom_cart(&prg, if conflicts { 2 } else { 0 });
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random AxROM program");
    }

    /// Random programs on a 128 KiB BNROM board: stray writes to $8000-$FFFF, ANDed with the
    /// ROM byte, replace all of the running code.
    #[test]
    fn random_bnrom_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        lockstep(&bnrom_cart(&prg), 4, |f| (f as u8).wrapping_mul(37), "random BNROM program");
    }

    /// Random programs on a 64 KiB NINA-001 board with 64 KiB of CHR-ROM: stray writes to
    /// $7FFD-$7FFF replace all of the running code and switch CHR banks while the PPU renders,
    /// and the rest of the registers' page, read-only for the fast path, is RAM that code may
    /// run from.
    #[test]
    fn random_nina_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        lockstep(&nina_cart(&prg), 4, |f| (f as u8).wrapping_mul(37), "random NINA-001 program");
    }

    /// Random programs on a 128 KiB GxROM board with 32 KiB of CHR-ROM: stray writes to
    /// $8000-$FFFF, ANDed with the ROM byte, replace all of the running code and switch CHR
    /// banks while the PPU renders.
    #[test]
    fn random_gxrom_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        let cart = gxrom_cart(&prg);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random GxROM program");
    }

    /// Random programs on a 128 KiB mapper 140 board with 128 KiB of CHR-ROM: stray writes to
    /// $6000-$7FFF replace all of the running code and switch CHR banks while the PPU renders,
    /// and reads there are open bus.
    #[test]
    fn random_jaleco140_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        let cart = jaleco140_cart(&prg);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random mapper 140 program");
    }

    /// Random programs on a 128 KiB mapper 86 board with 64 KiB of CHR-ROM: stray writes to
    /// $6000-$6FFF replace all of the running code and switch CHR banks while the PPU renders,
    /// those to $7000-$7FFF (the speech chip) do nothing, and reads there are open bus.
    #[test]
    fn random_jaleco86_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        let cart = jaleco86_cart(&prg);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random mapper 86 program");
    }

    /// Random programs on a 128 KiB MMC2 or MMC4 board: stray writes switch the PRG bank under
    /// running code, the CHR banks and the mirroring, while the PPU's fetches of tiles $FD and
    /// $FE (and stray $2007 reads) switch the latches.
    #[test]
    fn random_mmc2_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xE000u16..0xFFF0,
        mapper in prop_oneof![Just(9u8), Just(10)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&mmc2_cart(&prg, mapper), 4, |f| (f as u8).wrapping_mul(37), "random MMC2/MMC4 program");
    }

    /// Random programs on a 128 KiB VRC1 board: stray writes switch the PRG banks under running
    /// code, the CHR banks and the mirroring (or not, with four nametables).
    #[test]
    fn random_vrc1_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xE000u16..0xFFF0,
        four_screen in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&vrc1_cart(&prg, four_screen), 4, |f| (f as u8).wrapping_mul(37), "random VRC1 program");
    }

    /// Random programs on a 32 KiB CNROM board: stray writes to $8000-$FFFF switch CHR banks
    /// while the PPU renders, with and without bus conflicts.
    #[test]
    fn random_cnrom_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x8000),
        reset in 0x8000u16..0xFFF0,
        conflicts in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        let cart = cnrom_cart(&prg, if conflicts { 2 } else { 0 });
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random CNROM program");
    }

    /// Random programs on a 32 KiB mapper 185 board: stray writes to $8000-$FFFF turn the
    /// CHR-ROM on and off while the PPU renders, and without a submapper, stray reads of $2007
    /// turn it on.
    #[test]
    fn random_cnrom185_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x8000),
        reset in 0x8000u16..0xFFF0,
        submapper in prop_oneof![Just(0u8), Just(4), Just(5), Just(6), Just(7)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        let cart = cnrom185_cart(&prg, submapper);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random mapper 185 program");
    }

    /// Random programs on a 32 KiB CPROM board: stray writes to $8000-$FFFF switch the CHR-RAM
    /// page at PPU $1000 while the PPU renders, with bus conflicts, and stray writes to $2007
    /// fill the pages.
    #[test]
    fn random_cprom_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x8000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        let cart = cprom_cart(&prg);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random CPROM program");
    }

    /// Random programs on a 32 KiB mapper 87 board: stray writes to $6000-$7FFF switch CHR banks
    /// while the PPU renders, and reads there are open bus.
    #[test]
    fn random_j87_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x8000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        lockstep(&j87_cart(&prg), 4, |f| (f as u8).wrapping_mul(37), "random mapper 87 program");
    }

    /// Random programs on a 32 KiB mapper 184 board: stray writes to $6000-$7FFF switch both
    /// 4 KiB CHR banks while the PPU renders, and reads there are open bus.
    #[test]
    fn random_sunsoft1_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x8000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        lockstep(&sunsoft1_cart(&prg), 4, |f| (f as u8).wrapping_mul(37), "random mapper 184 program");
    }

    /// Random programs on a 64 KiB MMC3 board (`board` 0), a TxSROM board (1), whose CHR banks
    /// also select the nametables, or a TQROM board (2), whose CHR banks also select CHR-RAM:
    /// stray writes switch PRG/CHR banks under running code, toggle PRG-RAM protection and
    /// program the scanline IRQ.
    #[test]
    fn random_mmc3_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xE000u16..0xFFF0,
        board in 0..3u8,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        let (cart, what) = match board {
            0 => (mmc3_cart(&prg), "random MMC3 program"),
            1 => (txsrom_cart(&prg), "random TxSROM program"),
            _ => (tqrom_cart(&prg), "random TQROM program"),
        };
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), what);
    }

    /// Random programs on the 256 KiB NES-QJ board: stray writes switch the block, which $A001
    /// lets them do or not, and the MMC3's banks under running code, and program the scanline
    /// IRQ.
    #[test]
    fn random_qj_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x40000),
        reset in 0xE000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        // Block 0 at power-on: $E000 shows its last bank.
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&qj_cart(&prg), 4, |f| (f as u8).wrapping_mul(37), "random NES-QJ program");
    }

    /// Random programs on the 256 KiB PAL-ZZ board: stray writes switch the block, which $A001
    /// lets them do or not, and the MMC3's banks under running code, and program the scanline
    /// IRQ.
    #[test]
    fn random_zz_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x40000),
        reset in 0xE000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        // Block 0 at power-on: $E000 shows bank 7.
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        lockstep(&zz_cart(&prg), 4, |f| (f as u8).wrapping_mul(37), "random PAL-ZZ program");
    }

    /// Random programs on a 64 KiB MMC1 or MMC1A board: stray writes feed the serial port
    /// (read-modify-write instructions included) and switch PRG/CHR banks, mirroring and
    /// PRG-RAM under running code.
    #[test]
    fn random_mmc1_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xC000u16..0xFFF0,
        sorom in any::<bool>(),
        mmc1a in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        lockstep(&mmc1_cart(&prg, sorom, mmc1a), 4, |f| (f as u8).wrapping_mul(37), "random MMC1 program");
    }

    /// Random programs on the 256 KiB NES-EVENT board: stray writes feed the MMC1's serial
    /// port, which unlocks PRG-ROM, switches chips and banks, the mirroring and PRG-RAM, and
    /// starts and stops the timer.
    #[test]
    fn random_nes_event_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x40000),
        reset in 0xC000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        // Locked at power-on, $C000 shows the first chip's second 16 KiB.
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        lockstep(&nes_event_cart(&prg), 4, |f| (f as u8).wrapping_mul(37), "random NES-EVENT program");
    }

    /// Random programs on a 64 KiB MMC5 board: stray writes reach its registers (PRG modes
    /// with RAM at $8000-$DFFF, CHR banks, ExRAM, the split, the scanline IRQ, audio).
    #[test]
    fn random_mmc5_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xE000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        lockstep(&mmc5_cart(&prg), 4, |f| (f as u8).wrapping_mul(37), "random MMC5 program");
    }

    /// Random programs on a 64 KiB Bandai FCG board (mapper 16, or 159 with the X24C01), on
    /// mapper 153, whose halves of PRG-ROM hold the program repeated and the program rotated
    /// by 8 KiB, or on the Datach (mapper 157), with the program repeated and cards swiped:
    /// stray writes switch banks, halves and the mirroring, drive the EEPROMs or the WRAM
    /// enable and program the CPU-cycle IRQ, and stray reads see the barcode reader.
    #[test]
    fn random_bandai_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xC000u16..0xFFF0,
        (mapper, submapper) in prop_oneof![Just((16u8, 0u8)), Just((16, 4)), Just((16, 5)), Just((159, 0)), Just((153, 0)), Just((157, 0))],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        let cart = if mapper == 153 {
            let rotated = prg[0x2000..].iter().chain(&prg[..0x2000]);
            let halves: Vec<u8> = prg.iter().cycle().take(0x40000).chain(rotated.cycle().take(0x40000)).copied().collect();
            bandai153_cart(&halves)
        } else if mapper == 157 {
            datach_cart(&prg.repeat(4))
        } else {
            bandai_cart(&prg, mapper, submapper)
        };
        let input = |f| (f as u8).wrapping_mul(37);
        let swipe = |f, nes: &mut Nes| if mapper == 157 { swipe_cards(f, nes) };
        lockstep_doing(CHAINED, &cart, 4, input, swipe, "random Bandai program");
    }

    /// Random programs on a 64 KiB Namco 163 board: stray writes switch PRG and CHR banks and
    /// nametables, protect PRG-RAM, drive the chip RAM and the sound, and program the IRQ.
    #[test]
    fn random_namco163_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xE000u16..0xFFF0,
        submapper in prop_oneof![Just(0u8), Just(2), Just(5)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        lockstep(&namco163_cart(&prg, submapper), 4, |f| (f as u8).wrapping_mul(37), "random Namco 163 program");
    }

    /// Random programs on a 64 KiB VRC2 or VRC4 board: stray writes switch PRG and CHR banks,
    /// the mirroring, swap mode and PRG-RAM, program the IRQ and toggle the VRC2's latch, which
    /// stray reads see.
    #[test]
    fn random_vrc4_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xE000u16..0xFFF0,
        mapper in prop_oneof![Just(21u8), Just(22), Just(23), Just(25)],
        submapper in 0u8..5,
        ram in prop_oneof![Just(0u8), Just(0x05), Just(0x70)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        // Mapper 22 has no submappers.
        let submapper = if mapper == 22 { 0 } else { submapper };
        let cart = vrc4_cart(&prg, mapper, submapper, ram);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random VRC2/VRC4 program");
    }

    /// Random programs on a 64 KiB VRC6 board: stray writes switch PRG and CHR banks, the PPU
    /// banking style (CHR in the nametables among them) and PRG-RAM, and program the IRQ.
    #[test]
    fn random_vrc6_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xE000u16..0xFFF0,
        mapper in prop_oneof![Just(24u8), Just(26)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        lockstep(&vrc6_cart(&prg, mapper), 4, |f| (f as u8).wrapping_mul(37), "random VRC6 program");
    }

    /// Random programs on a 64 KiB VRC7 board: stray writes switch PRG and CHR banks, the
    /// mirroring and PRG-RAM, program the IRQ and write the audio ports.
    #[test]
    fn random_vrc7_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xE000u16..0xFFF0,
        submapper in prop_oneof![Just(0u8), Just(1), Just(2)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        lockstep(&vrc7_cart(&prg, submapper), 4, |f| (f as u8).wrapping_mul(37), "random VRC7 program");
    }

    /// Random programs on a 64 KiB FME-7 board: stray writes select commands and run them,
    /// which switch PRG and CHR banks, the mirroring and what $6000 shows (ROM, PRG-RAM or open
    /// bus), and program the IRQ.
    #[test]
    fn random_fme7_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x10000),
        reset in 0xE000u16..0xFFF0,
        ram in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0xFFFC] = reset as u8;
        prg[0xFFFD] = (reset >> 8) as u8;
        lockstep(&fme7_cart(&prg, ram), 4, |f| (f as u8).wrapping_mul(37), "random FME-7 program");
    }

    /// Random programs on a 128 KiB VRC3 board: stray writes switch the PRG bank at $8000 and
    /// program the IRQ counter in both modes.
    #[test]
    fn random_vrc3_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xC000u16..0xFFF0,
        ram in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&vrc3_cart(&prg, ram), 4, |f| (f as u8).wrapping_mul(37), "random VRC3 program");
    }

    /// Random programs on a 128 KiB H3001 board: stray writes switch PRG and CHR banks, the
    /// PRG layout and the mirroring, and program the IRQ counter.
    #[test]
    fn random_h3001_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xE000u16..0xFFF0,
        ram in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&h3001_cart(&prg, ram), 4, |f| (f as u8).wrapping_mul(37), "random H3001 program");
    }

    /// Random programs on a 128 KiB Sunsoft-3 board: stray writes switch the PRG and CHR banks
    /// and the mirroring, write the IRQ counter a byte at a time, start and stop it, and
    /// acknowledge its IRQ.
    #[test]
    fn random_sunsoft3_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xC000u16..0xFFF0,
        ram in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&sunsoft3_cart(&prg, ram), 4, |f| (f as u8).wrapping_mul(37), "random Sunsoft-3 program");
    }

    /// Random programs on a 128 KiB SS88006 board: stray writes switch PRG and CHR banks a
    /// nibble at a time, the mirroring and the PRG-RAM's enable and protection, and program the
    /// IRQ counter.
    #[test]
    fn random_ss88006_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xE000u16..0xFFF0,
        ram in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&ss88006_cart(&prg, ram), 4, |f| (f as u8).wrapping_mul(37), "random SS88006 program");
    }

    /// Random programs on a 128 KiB mapper 78 board: stray writes to $8000-$FFFF, ANDed with
    /// the ROM byte, switch the bank at $8000 under running code, and the CHR bank and the
    /// mirroring (either wiring) while the PPU renders.
    #[test]
    fn random_irem74161_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xC000u16..0xFFF0,
        single_screen in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        let cart = irem74161_cart(&prg, if single_screen { 1 } else { 3 });
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random mapper 78 program");
    }

    /// Random programs on a 128 KiB mapper 33 board: stray writes to $8000-$BFFF switch the
    /// banks at $8000 and $A000 under running code, and the CHR banks and the mirroring while
    /// the PPU renders.
    #[test]
    fn random_tc0190_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xC000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&tc0190_cart(&prg, 33), 4, |f| (f as u8).wrapping_mul(37), "random mapper 33 program");
    }

    /// Random programs on a 128 KiB mapper 48 board: as on mapper 33, plus stray writes to
    /// the IRQ registers and the mirroring register at $E000-$FFFF while the PPU renders.
    #[test]
    fn random_tc0690_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xC000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&tc0190_cart(&prg, 48), 4, |f| (f as u8).wrapping_mul(37), "random mapper 48 program");
    }

    /// Random programs on Nantettatte!! Baseball's board with an option ROM: stray writes
    /// switch the bank at $8000 between the internal ROM and the option ROM under running
    /// code, restart the licensing timer, and switch the CHR banks, the nametable banks and the
    /// nametable mode while the PPU renders.
    #[test]
    fn random_sunsoft4_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x24000),
        reset in 0xC000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&sunsoft4_cart(&prg, 1), 4, |f| (f as u8).wrapping_mul(37), "random mapper 68 program");
    }

    /// Random programs on a 128 KiB Namco 108 board (mapper 206, or 88 with its CHR halves, or
    /// 154 with its one-screen page too, or 76 with its 2 KiB CHR banks, or 95 with its
    /// nametables from the CHR banks): stray writes to $8000-$9FFF select registers and switch
    /// the banks at $8000 and $A000 under running code, and the CHR banks (and on 154, writes
    /// anywhere in $8000-$FFFF the page) while the PPU renders.
    #[test]
    fn random_namco108_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xC000u16..0xFFF0,
        mapper in prop_oneof![Just(206u8), Just(88), Just(154), Just(76), Just(95)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        let what = format!("random mapper {mapper} program");
        lockstep(&namco108_cart(&prg, mapper), 4, |f| (f as u8).wrapping_mul(37), &what);
    }

    /// Random programs on a 128 KiB mapper 210 board (the 340, or the 175 with PRG-RAM): stray
    /// writes switch the banks at $8000-$DFFF under running code, and the CHR banks, the 340's
    /// mirroring and the 175's PRG-RAM enable while the PPU renders.
    #[test]
    fn random_namco175_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xE000u16..0xFFF0,
        submapper in prop_oneof![Just(1u8), Just(2)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        let what = format!("random mapper 210 submapper {submapper} program");
        lockstep(&namco175_cart(&prg, submapper), 4, |f| (f as u8).wrapping_mul(37), &what);
    }

    /// Random programs on a 128 KiB G-101 board (or Major League's, without $9000, or with
    /// PRG-RAM like Image Fight): stray writes switch the PRG banks at $8000-$DFFF and the PRG
    /// mode under running code, and the CHR banks and the mirroring while the PPU renders.
    #[test]
    fn random_g101_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xE000u16..0xFFF0,
        submapper in prop_oneof![Just(0u8), Just(1)],
        ram in any::<bool>(),
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        let what = format!("random mapper 32 submapper {submapper} program");
        lockstep(&g101_cart(&prg, submapper, ram), 4, |f| (f as u8).wrapping_mul(37), &what);
    }

    /// Random programs on a 128 KiB X1-005 board (mapper 80, or 207, whose CHR banks select the
    /// nametables), with the RAM enabled at reset and the absolute stores, increments,
    /// decrements and loads aimed at the board's registers ($7EF0-$7EFF, or their mirror at
    /// $7E70) and its RAM: they switch the PRG banks at $8000-$DFFF under running code, the CHR
    /// banks and the mirroring while the PPU renders, and the RAM enable.
    #[test]
    fn random_x1005_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xE000u16..0xFFF0,
        mapper in prop_oneof![Just(80u8), Just(207)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        for i in 0..prg.len() - 2 {
            // STY, STA, STX, STA abs,Y, STA abs,X, INC, INC abs,X, DEC, DEC abs,X, LDA, LDA abs,X
            // and LDA abs,Y.
            if matches!(prg[i], 0x8C | 0x8D | 0x8E | 0x99 | 0x9D | 0xEE | 0xFE | 0xCE | 0xDE | 0xAD | 0xBD | 0xB9) {
                let lo = prg[i + 1];
                (prg[i + 1], prg[i + 2]) = if lo & 0x40 != 0 { (lo, 0x7F) } else { (0x70 | lo & 0x8F, 0x7E) };
            }
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        // LDA #$A3 / STA $7EF8 at reset.
        let at = usize::from(reset - 0xE000) + 0x1E000;
        prg[at..at + 5].copy_from_slice(&[0xA9, 0xA3, 0x8D, 0xF8, 0x7E]);
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        let what = format!("random mapper {mapper} program");
        lockstep(&x1005_cart(&prg, mapper, mapper == 80), 4, |f| (f as u8).wrapping_mul(37), &what);
    }

    /// Random programs on a 128 KiB X1-017 board (mapper 82, or 552 with the bits of the PRG bank
    /// registers in the other order), with the RAM enabled at reset and the absolute stores,
    /// increments, decrements and loads aimed at the board's registers ($7EF0-$7EFF) and at
    /// $6000-$7FFF, where its RAM is: they switch the PRG banks at $8000-$DFFF under running
    /// code, the CHR banks, their inversion and the mirroring while the PPU renders, and the RAM
    /// enables, and read the RAM or the pull-downs.
    #[test]
    fn random_x1017_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xE000u16..0xFFE0,
        mapper in prop_oneof![Just(82u16), Just(552)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        for i in 0..prg.len() - 2 {
            // STY, STA, STX, STA abs,Y, STA abs,X, INC, INC abs,X, DEC, DEC abs,X, LDA, LDA abs,X
            // and LDA abs,Y.
            if matches!(prg[i], 0x8C | 0x8D | 0x8E | 0x99 | 0x9D | 0xEE | 0xFE | 0xCE | 0xDE | 0xAD | 0xBD | 0xB9) {
                let lo = prg[i + 1];
                (prg[i + 1], prg[i + 2]) = if lo & 0x40 != 0 { (lo, 0x60 | lo & 0x1F) } else { (0xF0 | lo & 0x0F, 0x7E) };
            }
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        // LDA #$CA / STA $7EF7 / LDA #$69 / STA $7EF8 / LDA #$84 / STA $7EF9 at reset.
        let at = usize::from(reset - 0xE000) + 0x1E000;
        prg[at..at + 15].copy_from_slice(&[
            0xA9, 0xCA, 0x8D, 0xF7, 0x7E, 0xA9, 0x69, 0x8D, 0xF8, 0x7E, 0xA9, 0x84, 0x8D, 0xF9, 0x7E,
        ]);
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        let what = format!("random mapper {mapper} program");
        lockstep(&x1017_cart(&prg, mapper), 4, |f| (f as u8).wrapping_mul(37), &what);
    }

    /// Random programs on a 128 KiB mapper 70 or 152 board: stray writes to $8000-$FFFF, ANDed
    /// with the ROM byte, switch the bank at $8000 under running code, and the CHR bank and
    /// mapper 152's page while the PPU renders.
    #[test]
    fn random_bandai74161_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xC000u16..0xFFF0,
        mapper in prop_oneof![Just(70u8), Just(152)],
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        let what = format!("random mapper {mapper} program");
        lockstep(&bandai74161_cart(&prg, mapper), 4, |f| (f as u8).wrapping_mul(37), &what);
    }

    /// Random programs on a 128 KiB mapper 72 board: stray writes to $8000-$FFFF, ANDed with
    /// the ROM byte, switch the bank at $8000 under running code and the CHR bank while the PPU
    /// renders, when their strobe bit rises.
    #[test]
    fn random_jf17_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0xC000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x1FFFC] = reset as u8;
        prg[0x1FFFD] = (reset >> 8) as u8;
        lockstep(&jf17_cart(&prg, 72), 4, |f| (f as u8).wrapping_mul(37), "random mapper 72 program");
    }

    /// Random programs on a 256 KiB mapper 92 board: the same, with the switchable bank at
    /// $C000, where the CPU also takes its vectors from.
    #[test]
    fn random_jf19_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x40000),
        reset in 0x8000u16..0xBFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        // The reset vector of bank 0, which comes up at $C000 too, into the fixed bank.
        prg[0x3FFC] = reset as u8;
        prg[0x3FFD] = (reset >> 8) as u8;
        lockstep(&jf17_cart(&prg, 92), 4, |f| (f as u8).wrapping_mul(37), "random mapper 92 program");
    }

    /// Random programs on a 128 KiB mapper 77 board with 32 KiB of CHR-ROM: stray writes to
    /// $8000-$FFFF, ANDed with the ROM byte, replace all of the running code and switch the
    /// CHR-ROM bank while the PPU renders.
    #[test]
    fn random_lrog017_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x20000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        // The reset vector of bank 0, which comes up at $8000.
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        lockstep(&lrog017_cart(&prg), 4, |f| (f as u8).wrapping_mul(37), "random mapper 77 program");
    }

    /// Random programs copied into RAM and executed there (self-checking blocks, mirrors).
    #[test]
    fn random_ram_programs_match_interpreter(
        code in proptest::collection::vec(any::<u8>(), 0x200),
        entry in 0x0300u16..0x0480,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        // Loader: copy 512 bytes from $8100 to $0300 (and mirror-execute), then JMP entry.
        let mut prg = vec![0xEAu8; 0x8000];
        let loader: Vec<u8> = vec![
            0xA2, 0x00,             // LDX #0
            0xBD, 0x00, 0x81,       // LDA $8100,X
            0x9D, 0x00, 0x03,       // STA $0300,X
            0xBD, 0x00, 0x82,       // LDA $8200,X
            0x9D, 0x00, 0x04,       // STA $0400,X
            0xE8,                   // INX
            0xD0, 0xF1,             // BNE -15
            0x4C, entry as u8, (entry >> 8) as u8, // JMP entry
        ];
        prg[..loader.len()].copy_from_slice(&loader);
        let mut code = code;
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in code.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x100..0x300].copy_from_slice(&code);
        prg[0x7FFC] = 0x00;
        prg[0x7FFD] = 0x80;
        let cart = cart_from_prg(&prg);
        lockstep(&cart, 4, |_| 0, "random RAM program");
    }
}
