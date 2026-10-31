use std::path::Path;

use okfc_core::cart::{Cartridge, HeaderFormat, Mirroring, Timing};

/// nestest.nes from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other/nestest.nes");

#[test]
fn parses_nestest_rom() {
    if !Path::new(NESTEST).exists() {
        eprintln!("skipping: {NESTEST} not found (run scripts/fetch-test-roms.sh)");
        return;
    }
    let cart = Cartridge::load(NESTEST).expect("failed to load nestest.nes");
    let h = &cart.header;
    assert_eq!(h.format, HeaderFormat::INes);
    assert_eq!(h.mapper, 0);
    assert_eq!(h.prg_rom_size, 16 * 1024);
    assert_eq!(h.chr_rom_size, 8 * 1024);
    assert_eq!(h.mirroring, Mirroring::Horizontal);
    assert_eq!(h.timing, Timing::Ntsc);
    assert!(!h.trainer);
    // The reset vector sits at the end of PRG ($FFFC; the 16K PRG is mirrored at $C000).
    let reset = u16::from_le_bytes([cart.prg_rom[0x3FFC], cart.prg_rom[0x3FFD]]);
    assert_eq!(reset, 0xC004);
}
