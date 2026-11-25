//! System-level tests: frames, save states, fastmem behaviour seen through the CPU, cold boot.

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::cpu::CpuBus;
use okfc_core::savestate::SaveStateError;
use okfc_core::system::BusWatch;

/// nestest.nes from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/roms/external/visual/other/nestest.nes");

/// The nestest cartridge, or `None` (with a note) if the ROM is not available.
fn nestest_cart() -> Option<Cartridge> {
    if !std::path::Path::new(NESTEST).exists() {
        eprintln!("skipping: {NESTEST} not found (run scripts/fetch-test-roms.sh)");
        return None;
    }
    Some(Cartridge::load(NESTEST).unwrap())
}

/// nestest in automation mode, or `None` if the ROM is not available.
fn nestest() -> Option<Nes> {
    let mut nes = Nes::new(&nestest_cart()?).unwrap();
    nes.cpu.pc = 0xC000;
    Some(nes)
}

fn trace(nes: &mut Nes, n: usize) -> Vec<String> {
    (0..n)
        .map(|_| {
            let l = nes.trace_line();
            nes.step();
            l
        })
        .collect()
}

#[test]
fn save_state_round_trip_is_deterministic() {
    let Some(mut nes) = nestest() else { return };
    trace(&mut nes, 3000);
    let state = nes.save_state();
    let expected = trace(&mut nes, 3000);

    // Restore into the same console after it moved on, and into a fresh console.
    nes.load_state(&state).unwrap();
    assert_eq!(trace(&mut nes, 3000), expected);

    let Some(mut fresh) = nestest() else { return };
    fresh.load_state(&state).unwrap();
    assert_eq!(trace(&mut fresh, 3000), expected);
}

#[test]
fn save_state_rejects_garbage() {
    let Some(mut nes) = nestest() else { return };
    assert!(matches!(nes.load_state(b"nope"), Err(SaveStateError::BadMagic)));
    let mut state = nes.save_state();
    state[8] = 99;
    assert!(matches!(nes.load_state(&state), Err(SaveStateError::Version { found: 99, .. })));
}

#[test]
fn frames_have_ntsc_length() {
    let Some(mut nes) = nestest() else { return };
    // nestest in automation mode runs off the end of its code; reset into the normal menu.
    nes.reset();
    // Align to a frame boundary first.
    nes.run_frame();
    let start = nes.cycles();
    // run_frame stops at an instruction boundary (up to ~7 cycles late), so average over
    // many frames.
    for _ in 0..100 {
        nes.run_frame();
    }
    let per_frame = (nes.cycles() - start) as f64 / 100.0;
    // 341 × 262 dots / 3, minus half a dot on average when rendering skips odd-frame dots.
    assert!((29780.3..29780.9).contains(&per_frame), "cycles per frame: {per_frame}");
    assert_eq!(nes.frame_count(), 101);
}

#[test]
fn rom_is_write_protected_and_ram_is_mirrored() {
    let Some(mut nes) = nestest() else { return };
    let before = nes.bus.peek(0xC000);
    nes.bus.write(0xC000, !before);
    assert_eq!(nes.bus.peek(0xC000), before, "write to PRG-ROM must not stick");
    nes.bus.write(0x1ABC, 0x5A);
    assert_eq!(nes.bus.read(0x02BC), 0x5A);
    // 16 KiB PRG-ROM is mirrored at $8000 and $C000.
    assert_eq!(nes.bus.peek(0x8123), nes.bus.peek(0xC123));
}

/// Run nestest's interactive menu, press Start to run all tests, and hash the final screen
/// (which shows "OK" next to every test group).
fn nestest_screen_hash() -> Option<String> {
    use okfc_core::input::buttons;
    let mut nes = Nes::new(&nestest_cart()?).unwrap();
    for frame in 0..300u64 {
        nes.set_buttons(0, if (60..=64).contains(&frame) { buttons::START } else { 0 });
        nes.run_frame();
    }
    let bytes: Vec<u8> = nes.frame_buffer().iter().flat_map(|p| p.to_le_bytes()).collect();
    Some(sha1_smol::Sha1::from(&bytes).digest().to_string())
}

#[test]
fn nestest_screen_golden() {
    let Some(hash) = nestest_screen_hash() else { return };
    assert_eq!(hash, GOLDEN_NESTEST_SCREEN);
}

/// Hash of the "all tests OK" screen (verified visually against a PNG dump).
const GOLDEN_NESTEST_SCREEN: &str = "b48815548a4aaa2e6c872c84948b9962c6c09a3a";

/// A NES 2.0 cartridge of mapper `n` with `prg_units` 16 KiB of PRG-ROM, `chr_rom` bytes of
/// CHR-ROM full of 0xC5 and 8 KiB of CHR-RAM, which boards with CHR-ROM ignore unless they
/// have both (TQROM).
fn chr_ram_cart(n: u16, prg_units: u8, chr_rom: usize) -> Cartridge {
    let [lo, hi] = n.to_le_bytes();
    let chr_units = (chr_rom / 0x2000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, lo << 4, lo & 0xF0 | 0x08, hi & 0x0F, 0, 0, 0x07];
    img.resize(16 + usize::from(prg_units) * 0x4000, 0xEA);
    img.resize(img.len() + chr_rom, 0xC5);
    Cartridge::from_bytes(&img).unwrap()
}

/// A cold boot gives every board the CHR-RAM of a new console.
#[test]
fn cold_boot_clears_chr_ram_and_keeps_chr_rom() {
    let (mut boards, mut both) = (Vec::new(), Vec::new());
    for n in 0..0x1000 {
        for chr_rom in [0, 0x10000] {
            // 128 KiB of PRG-ROM, or 32 KiB for boards that cannot switch banks.
            let Some(mut nes) = [8, 2].into_iter().find_map(|prg| Nes::new(&chr_ram_cart(n, prg, chr_rom)).ok()) else {
                continue;
            };
            let m = &mut nes.bus.mapper;
            let len = m.chr_len();
            // The RAM follows the ROM.
            for i in chr_rom..len {
                m.chr_poke(i, 0x5A);
            }
            nes.power_on();
            let m = &nes.bus.mapper;
            let rom_kept = (0..chr_rom.min(len)).all(|i| m.chr_peek(i) == 0xC5);
            let ram_cleared = (chr_rom..len).all(|i| m.chr_peek(i) == 0);
            assert!(
                rom_kept && ram_cleared,
                "mapper {n}, {chr_rom} bytes of CHR-ROM: ROM kept {rom_kept}, RAM cleared {ram_cleared}"
            );
            if chr_rom == 0 {
                boards.push(n);
            } else if len > chr_rom {
                both.push(n);
            }
        }
    }
    eprintln!("CHR-RAM checked on mappers {boards:?}, after CHR-ROM on {both:?}");
    assert!(boards.len() > 30, "only {} boards took a CHR-RAM cartridge", boards.len());
    assert_eq!(both, [119], "boards with CHR-ROM and CHR-RAM");
}

/// A console with NROM whose CPU does not run: the tests drive its bus.
fn idle_console() -> Nes {
    Nes::new(&chr_ram_cart(0, 2, 0x2000)).unwrap()
}

/// Spend cycles reading RAM until `cycle` begins.
fn idle_until(nes: &mut Nes, cycle: u64) {
    while nes.cycles() < cycle {
        nes.bus.read(0x0000);
    }
}

/// With NMI enabled in cycle 10 and rendering off, the cycle at whose end the interrupt sample
/// first sees the NMI output of the `n`th vblank (from 1).
fn first_nmi_sample(n: usize) -> u64 {
    let mut nes = idle_console();
    idle_until(&mut nes, 10);
    nes.bus.write(0x2000, 0x80);
    let (mut seen, mut before) = (0, nes.bus.nmi_line());
    loop {
        nes.bus.read(0x0000);
        let now = nes.bus.nmi_line();
        if now && !before {
            seen += 1;
            if seen == n {
                return nes.cycles() - 1;
            }
        }
        before = now;
    }
}

/// Read $2002 in the cycle `delta` cycles from the one at whose end the interrupt sample first
/// sees the NMI output of the `n`th vblank: whether the read sees the vblank flag, and whether a
/// sample sees the NMI output of that vblank.
fn read_status_near_vblank(n: usize, delta: i64) -> (bool, bool) {
    let first = first_nmi_sample(n);
    let mut nes = idle_console();
    idle_until(&mut nes, 10);
    nes.bus.write(0x2000, 0x80);
    let mut nmi = false;
    while nes.cycles() < first.checked_add_signed(delta).unwrap() {
        nes.bus.read(0x0000);
        nmi |= nes.cycles() > first - 10 && nes.bus.nmi_line();
    }
    let flag = nes.bus.read(0x2002) & 0x80 != 0;
    for _ in 0..30 {
        nmi |= nes.bus.nmi_line();
        nes.bus.read(0x0000);
    }
    (flag, nmi)
}

/// Reads meet the PPU two dots after the interrupt sample before them (see `SysBus`). With
/// rendering off a frame is 89342 dots, 2 modulo 3, so over three vblanks the read in the cycle
/// whose sample first sees the vblank flag meets the dot that sets it one dot early, on it and
/// one dot late. The hardware reads the flag clear and suppresses flag and NMI one dot early,
/// reads it set and suppresses the NMI on it or one dot late, and behaves normally further away
/// (nesdev wiki, PPU frame timing). Reads a dot earlier or later fail this, as they fail
/// ppu_vbl_nmi's 06-suppression.
#[test]
fn status_read_near_vblank_suppresses_as_on_hardware() {
    let mut at = Vec::new();
    for n in 1..=3 {
        assert_eq!(read_status_near_vblank(n, -1), (false, true), "vblank {n}, read one cycle early");
        at.push(read_status_near_vblank(n, 0));
        assert_eq!(read_status_near_vblank(n, 1), (true, true), "vblank {n}, read one cycle late");
    }
    at.sort();
    assert_eq!(at, [(false, false), (true, false), (true, false)], "reads in the cycle of the first sample");
}

/// Writes meet the PPU in the same dot of their CPU cycle as reads (see `SysBus`); with any
/// other, ppu_vbl_nmi's 10-even_odd_timing fails.
#[test]
fn reads_and_writes_meet_the_ppu_in_the_same_dot_of_a_cycle() {
    let mut nes = idle_console();
    let mut watch = BusWatch::default();
    watch.add(0x2002, 0x2002, true, false);
    watch.add(0x2006, 0x2006, false, true);
    nes.set_watch(Some(watch));
    let dot = |nes: &Nes| {
        let p = nes.bus.watch.as_ref().unwrap().hit.unwrap().ppu;
        (p.frame, u64::from(p.scanline) * 341 + u64::from(p.dot))
    };
    for cycle in 100..103 {
        idle_until(&mut nes, cycle);
        nes.bus.read(0x2002);
        let (frame, read) = dot(&nes);
        nes.bus.write(0x2006, 0x00);
        assert_eq!(dot(&nes), (frame, read + 3), "read in cycle {cycle}, write in the next");
    }
}
