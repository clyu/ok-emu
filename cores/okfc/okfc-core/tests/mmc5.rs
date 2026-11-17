//! Mapper 5 (MMC5): PRG and CHR banking, PRG-RAM sizes and protection, ExRAM, nametable
//! sources and fill mode, extended attributes, the vertical split, 8x16 sprite banks, the
//! scanline IRQ and its forecasts, the multiplier, audio, save states and the reset button.
//!
//! Rendering is checked pixel by pixel on a board whose tiles are solid colours, and programs
//! that use every feature mid-frame are run with the PPU forecasting the IRQ against a PPU
//! caught up at every dot, and with the batched renderer against dot-by-dot rendering.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::{Access, Region};
use okfc_core::cart::Cartridge;
use okfc_core::clock::ConsoleRegion;
use okfc_core::mapper::{Mapper, Nametable};
use okfc_core::system::NesConfig;

/// 8 KiB PRG-ROM banks of the test board (128 KiB).
const PRG_BANKS: usize = 16;
/// 1 KiB CHR-ROM banks of the test board (128 KiB).
const CHR_BANKS: usize = 128;

/// PRG-RAM as the header describes it.
#[derive(Debug, Clone, Copy)]
enum Ram {
    /// iNES 1.0, which cannot give the size (the board gets 64 KiB).
    Ines { battery: bool },
    /// NES 2.0 with this much volatile and battery-backed RAM, in KiB.
    Nes2 { volatile: usize, battery: usize },
}

/// Colour (1-3) of every pixel of tile `tile` in 1 KiB CHR bank `bank`.
fn tile_color(bank: usize, tile: usize) -> u8 {
    ((bank * 7 + tile) % 3 + 1) as u8
}

/// MMC5 image with `prg` and `chr_banks` 1 KiB CHR-ROM banks. Every tile is solid
/// ([`tile_color`]), except that the last two bytes of each bank (in tile 63) hold the bank
/// number, high byte first.
fn image(prg: &[u8], chr_banks: usize, ram: Ram) -> Vec<u8> {
    let shift = |kib: usize| if kib == 0 { 0 } else { (kib * 1024 / 64).trailing_zeros() as u8 };
    let (battery, nes2, ram_sizes) = match ram {
        Ram::Ines { battery } => (battery, false, 0),
        Ram::Nes2 { volatile, battery } => (battery > 0, true, shift(volatile) | shift(battery) << 4),
    };
    let flags6 = 0x50 | if battery { 0x02 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, (chr_banks / 8) as u8, flags6];
    img.push(if nes2 { 0x08 } else { 0 });
    img.extend_from_slice(&[0, 0, ram_sizes, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    for bank in 0..chr_banks {
        let mut b = vec![0u8; 0x400];
        for (tile, t) in b.chunks_exact_mut(16).enumerate() {
            let c = tile_color(bank, tile);
            t[..8].fill(if c & 1 != 0 { 0xFF } else { 0 });
            t[8..].fill(if c & 2 != 0 { 0xFF } else { 0 });
        }
        b[0x3FE] = (bank >> 8) as u8;
        b[0x3FF] = bank as u8;
        img.extend(b);
    }
    img
}

fn cart(prg: &[u8], chr_banks: usize, ram: Ram) -> Cartridge {
    Cartridge::from_bytes(&image(prg, chr_banks, ram)).unwrap()
}

/// PRG whose 8 KiB banks start with their bank number; the reset vector points at an endless
/// loop at $E001, NMI and IRQ at an RTI at $E004.
fn idle_prg() -> Vec<u8> {
    let mut prg = vec![0xEA; PRG_BANKS * 0x2000];
    for b in 0..PRG_BANKS {
        prg[b * 0x2000] = b as u8;
    }
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last + 1..last + 5].copy_from_slice(&[0x4C, 0x01, 0xE0, 0x40]);
    prg[last + 0x1FFA..].copy_from_slice(&[0x04, 0xE0, 0x01, 0xE0, 0x04, 0xE0]);
    prg
}

fn idle_nes(ram: Ram) -> Nes {
    Nes::new(&cart(&idle_prg(), CHR_BANKS, ram)).unwrap()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn read(nes: &mut Nes, addr: u16) -> u8 {
    nes.bus.read_access(addr)
}

fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
}

/// CHR bank visible to $2007 in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u16; 8] {
    let m = &nes.bus.mapper;
    std::array::from_fn(|i| {
        let end = i as u16 * 0x400 + 0x3FF;
        u16::from(m.ppu_peek(end - 1)) << 8 | u16::from(m.ppu_peek(end))
    })
}

fn mmc5(nes: &Nes) -> &okfc_core::mapper::Mmc5 {
    match &nes.bus.mapper {
        Mapper::Mmc5(m) => m,
        other => panic!("not an MMC5: {}", other.name()),
    }
}

fn enable_ram_writes(nes: &mut Nes) {
    write(nes, 0x5102, 0x02);
    write(nes, 0x5103, 0x01);
}

#[test]
fn prg_modes() {
    let mut nes = idle_nes(Ram::Ines { battery: false });
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (5, "MMC5"));
    // Power-on: mode 3, ROM banks $FF (the last bank) everywhere.
    assert_eq!(prg_windows(&nes), [15; 4]);
    for (i, v) in [0x81, 0x82, 0x83, 0x84].into_iter().enumerate() {
        write(&mut nes, 0x5114 + i as u16, v);
    }
    assert_eq!(prg_windows(&nes), [1, 2, 3, 4]);
    // Mode 2: $5115 selects 16 KiB (bit 0 ignored), $5116 and $5117 8 KiB.
    write(&mut nes, 0x5100, 2);
    assert_eq!(prg_windows(&nes), [2, 3, 3, 4]);
    write(&mut nes, 0x5115, 0x85);
    assert_eq!(prg_windows(&nes), [4, 5, 3, 4]);
    // Mode 1: two 16 KiB banks.
    write(&mut nes, 0x5100, 1);
    assert_eq!(prg_windows(&nes), [4, 5, 4, 5]);
    write(&mut nes, 0x5117, 0x87);
    assert_eq!(prg_windows(&nes), [4, 5, 6, 7]);
    // Mode 0: one 32 KiB bank from $5117 (bits 0-1 ignored); bit 7 does not select RAM.
    write(&mut nes, 0x5100, 0);
    write(&mut nes, 0x5117, 0x0B);
    assert_eq!(prg_windows(&nes), [8, 9, 10, 11]);
    // Bank numbers wrap at the ROM size.
    write(&mut nes, 0x5100, 3);
    write(&mut nes, 0x5114, 0x80 | 21);
    assert_eq!(prg_windows(&nes)[0], 5);
    assert_eq!(read(&mut nes, 0x8000), 5, "fastmem view follows the switch");
}

#[test]
fn prg_ram_windows_and_write_protection() {
    let mut nes = idle_nes(Ram::Ines { battery: false });
    // The power-on protection values keep PRG-RAM read-only.
    assert_eq!(nes.bus.arena.access(0x6000), Access::Read);
    write(&mut nes, 0x6000, 0x11);
    assert_eq!(read(&mut nes, 0x6000), 0);
    enable_ram_writes(&mut nes);
    assert_eq!(nes.bus.arena.access(0x7FFF), Access::ReadWrite);
    write(&mut nes, 0x5113, 1);
    write(&mut nes, 0x6000, 0xA1);
    // $8000 shows the same RAM bank (bit 7 clear) and writes reach it.
    write(&mut nes, 0x5114, 0x01);
    assert_eq!(read(&mut nes, 0x8000), 0xA1);
    write(&mut nes, 0x8001, 0xB2);
    assert_eq!(read(&mut nes, 0x6001), 0xB2);
    // A 16 KiB RAM bank in mode 1: banks 2 and 3.
    write(&mut nes, 0x5100, 1);
    write(&mut nes, 0x5115, 0x02);
    write(&mut nes, 0xA000, 0xC3);
    write(&mut nes, 0x5113, 3);
    assert_eq!(read(&mut nes, 0x6000), 0xC3);
    // Changing either protection register protects the RAM again.
    write(&mut nes, 0x5103, 0x00);
    assert_eq!(nes.bus.arena.access(0x8000), Access::Read);
    write(&mut nes, 0x8000, 0x99);
    assert_ne!(read(&mut nes, 0x8000), 0x99);
}

/// What each PRG-RAM bank number shows on each board: `Some(chip offset)` or open bus.
#[test]
fn prg_ram_sizes() {
    let boards: [(Ram, usize, usize, [Option<usize>; 8]); 5] = [
        // EKROM: one 8 KiB chip, enabled while bit 2 is clear.
        (
            Ram::Nes2 { volatile: 0, battery: 8 },
            0x2000,
            0x2000,
            [Some(0), Some(0), Some(0), Some(0), None, None, None, None],
        ),
        // ETROM: two 8 KiB chips, bit 2 selects; only the first is battery-backed.
        (
            Ram::Nes2 { volatile: 8, battery: 8 },
            0x4000,
            0x2000,
            [Some(0), Some(0), Some(0), Some(0), Some(0x2000), Some(0x2000), Some(0x2000), Some(0x2000)],
        ),
        // EWROM: one 32 KiB chip.
        (
            Ram::Nes2 { volatile: 0, battery: 32 },
            0x8000,
            0x8000,
            [Some(0), Some(0x2000), Some(0x4000), Some(0x6000), None, None, None, None],
        ),
        // ELROM: no RAM.
        (Ram::Nes2 { volatile: 0, battery: 0 }, 0, 0, [None; 8]),
        // iNES 1.0: the 64 KiB superset, all of it kept with a battery.
        (Ram::Ines { battery: true }, 0x10000, 0x10000, std::array::from_fn(|b| Some(b * 0x2000))),
    ];
    for (ram, len, battery, banks) in boards {
        let mut nes = idle_nes(ram);
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), len, "{ram:?}");
        assert_eq!(nes.battery_ram().len(), battery, "{ram:?}");
        enable_ram_writes(&mut nes);
        for (bank, offset) in banks.iter().enumerate() {
            write(&mut nes, 0x5113, bank as u8);
            assert_eq!(nes.bus.arena.resolve(0x6123).map(|(_, o)| o), offset.map(|o| o + 0x123), "{ram:?} bank {bank}");
            if offset.is_some() {
                write(&mut nes, 0x6123, 0x40 | bank as u8);
            } else {
                nes.bus.open_bus = 0x5A;
                assert_eq!(read(&mut nes, 0x6123), 0x5A, "{ram:?} bank {bank}: open bus");
            }
        }
        // Each bank reads what the last write to its chip offset left there.
        let last_write: HashMap<usize, u8> =
            banks.iter().enumerate().filter_map(|(b, o)| o.map(|o| (o, 0x40 | b as u8))).collect();
        for (bank, offset) in banks.iter().enumerate() {
            if let Some(o) = offset {
                write(&mut nes, 0x5113, bank as u8);
                assert_eq!(read(&mut nes, 0x6123), last_write[o], "{ram:?} bank {bank}");
            }
        }
    }
}

#[test]
fn chr_modes_and_register_sets() {
    let mut nes = idle_nes(Ram::Ines { battery: false });
    // Power-on: 1 KiB pages, linear banks.
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
    for i in 0..8 {
        write(&mut nes, 0x5120 + i, 10 + i as u8);
    }
    assert_eq!(chr_windows(&nes), [10, 11, 12, 13, 14, 15, 16, 17]);
    // Bigger pages count in their own size and use the odd registers.
    write(&mut nes, 0x5101, 2);
    assert_eq!(chr_windows(&nes), [22, 23, 26, 27, 30, 31, 34, 35]);
    write(&mut nes, 0x5101, 1);
    assert_eq!(chr_windows(&nes), [52, 53, 54, 55, 68, 69, 70, 71]);
    write(&mut nes, 0x5101, 0);
    // 8 KiB bank 17 wraps at the 128 KiB CHR size to bank 1.
    assert_eq!(chr_windows(&nes), [8, 9, 10, 11, 12, 13, 14, 15]);

    // $5128-$512B serve both halves; $2007 sees them with 8x16 sprites when written last.
    write(&mut nes, 0x5101, 3);
    write(&mut nes, 0x2000, 0x20);
    assert_eq!(chr_windows(&nes)[0], 10, "set A was written last");
    for i in 0..4 {
        write(&mut nes, 0x5128 + i, 40 + i as u8);
    }
    assert_eq!(chr_windows(&nes), [40, 41, 42, 43, 40, 41, 42, 43]);
    write(&mut nes, 0x5101, 2);
    assert_eq!(chr_windows(&nes), [82, 83, 86, 87, 82, 83, 86, 87]);
    // With 8x8 sprites $5128-$512B are not used at all.
    write(&mut nes, 0x2000, 0x00);
    assert_eq!(chr_windows(&nes)[0], 22);
    write(&mut nes, 0x2000, 0x20);
    write(&mut nes, 0x5121, 5);
    assert_eq!(chr_windows(&nes)[..2], [10, 11]);
    // The view of the renderer's fast path agrees with single reads.
    let view = nes.bus.mapper.chr_view();
    for addr in (0..0x2000u16).step_by(7) {
        assert_eq!(view.read(addr), nes.bus.mapper.ppu_peek(addr), "${addr:04X}");
    }
}

#[test]
fn upper_chr_bits_are_latched_by_the_bank_writes() {
    // 1 MiB of CHR: 1 KiB banks need 10 bits.
    let mut nes = Nes::new(&cart(&idle_prg(), 1024, Ram::Ines { battery: false })).unwrap();
    write(&mut nes, 0x5130, 1);
    write(&mut nes, 0x5120, 5);
    write(&mut nes, 0x5130, 2);
    write(&mut nes, 0x5121, 6);
    write(&mut nes, 0x5130, 0);
    write(&mut nes, 0x5122, 7);
    assert_eq!(chr_windows(&nes)[..3], [0x105, 0x206, 7]);
    // 2 KiB pages take bit 0 of $5130 as their bank bit 8.
    write(&mut nes, 0x5101, 2);
    write(&mut nes, 0x5130, 1);
    write(&mut nes, 0x5121, 3);
    assert_eq!(chr_windows(&nes)[..2], [0x206, 0x207]);
}

#[test]
fn nametable_sources_exram_and_fill() {
    let mut nes = idle_nes(Ram::Ines { battery: false });
    let ppu_write = |nes: &mut Nes, addr: u16, v: u8| {
        write(nes, 0x2006, (addr >> 8) as u8);
        write(nes, 0x2006, addr as u8);
        write(nes, 0x2007, v);
    };
    let peek = |nes: &Nes, addr: u16| nes.bus.ppu.peek_vram(&nes.bus.mapper, addr);
    // Header mirroring is horizontal: $2000/$2400 on page 0, $2800/$2C00 on page 1.
    assert_eq!(nes.bus.mapper.nametable(1), Nametable::Ciram(0));
    assert_eq!(nes.bus.mapper.nametable(2), Nametable::Ciram(1));
    write(&mut nes, 0x5104, 0);
    write(&mut nes, 0x5105, 0b11_10_01_00);
    let tables: Vec<_> = (0..4).map(|n| nes.bus.mapper.nametable(n)).collect();
    assert_eq!(tables, [Nametable::Ciram(0), Nametable::Ciram(1), Nametable::Board, Nametable::Board]);
    for (addr, v) in [(0x2005, 0x11), (0x2405, 0x22), (0x2805, 0x33), (0x2C05, 0x44)] {
        ppu_write(&mut nes, addr, v);
    }
    write(&mut nes, 0x5106, 0x77);
    write(&mut nes, 0x5107, 2);
    assert_eq!([0x2005, 0x2405, 0x2805, 0x2C05].map(|a| peek(&nes, a)), [0x11, 0x22, 0x33, 0x77]);
    assert_eq!(peek(&nes, 0x2FC5), 0xAA, "fill attributes repeat the palette");
    assert_eq!(peek(&nes, 0x3805), 0x33, "$3000-$3EFF mirrors the nametables");
    // The CPU cannot read ExRAM in modes 0 and 1.
    nes.bus.open_bus = 0x5A;
    assert_eq!(read(&mut nes, 0x5C05), 0x5A);
    write(&mut nes, 0x5104, 2);
    assert_eq!(read(&mut nes, 0x5C05), 0x33);
    // ExRAM as a nametable reads as zeros in modes 2 and 3; PPU writes are dropped.
    assert_eq!(peek(&nes, 0x2805), 0);
    ppu_write(&mut nes, 0x2806, 0x55);
    assert_eq!(read(&mut nes, 0x5C06), 0);
    // Outside rendering, CPU writes in modes 0 and 1 store 0.
    write(&mut nes, 0x5C07, 0x66);
    write(&mut nes, 0x5104, 1);
    write(&mut nes, 0x5C07, 0x77);
    write(&mut nes, 0x5104, 2);
    assert_eq!(read(&mut nes, 0x5C07), 0);
    // Mode 3 is read-only.
    write(&mut nes, 0x5C08, 0x88);
    write(&mut nes, 0x5104, 3);
    write(&mut nes, 0x5C08, 0x99);
    assert_eq!(read(&mut nes, 0x5C08), 0x88);
}

#[test]
fn multiplier() {
    let mut nes = idle_nes(Ram::Ines { battery: false });
    for (a, b) in [(0u8, 0u8), (200, 251), (255, 255), (17, 3)] {
        write(&mut nes, 0x5205, a);
        write(&mut nes, 0x5206, b);
        let p = u16::from(a) * u16::from(b);
        assert_eq!((read(&mut nes, 0x5205), read(&mut nes, 0x5206)), (p as u8, (p >> 8) as u8));
    }
}

// ---------------------------------------------------------------------- rendering

/// Console with the idle program and `chr_banks` of CHR-ROM, a palette in which entry n holds
/// colour n, every tile of both CIRAM pages set to `tile` with palette 0, sprites hidden, and
/// ExRAM holding `exram` (written in mode 2; the mode is then set to `mode`).
fn render_setup(chr_banks: usize, tile: u8, exram: impl Fn(usize) -> u8, mode: u8) -> Nes {
    let mut nes = Nes::new(&cart(&idle_prg(), chr_banks, Ram::Ines { battery: false })).unwrap();
    write(&mut nes, 0x2003, 0);
    for _ in 0..256 {
        write(&mut nes, 0x2004, 0xF0);
    }
    write(&mut nes, 0x2006, 0x3F);
    write(&mut nes, 0x2006, 0x00);
    for i in 0..32 {
        write(&mut nes, 0x2007, i);
    }
    write(&mut nes, 0x2006, 0x20);
    write(&mut nes, 0x2006, 0x00);
    for i in 0..0x800 {
        write(&mut nes, 0x2007, if i & 0x3FF < 0x3C0 { tile } else { 0 });
    }
    write(&mut nes, 0x5104, 2);
    for i in 0..0x400 {
        write(&mut nes, 0x5C00 + i as u16, exram(i));
    }
    write(&mut nes, 0x5104, mode);
    write(&mut nes, 0x5105, 0x00);
    nes
}

/// Turn rendering on with `ctrl`, scroll 0, and render two frames.
fn render(nes: &mut Nes, ctrl: u8) {
    write(nes, 0x2000, ctrl);
    write(nes, 0x2005, 0);
    write(nes, 0x2005, 0);
    write(nes, 0x2001, 0x1E);
    nes.run_frame();
    nes.run_frame();
}

fn pixel(nes: &Nes, x: usize, y: usize) -> u8 {
    nes.frame_buffer()[y * 256 + x] as u8 & 0x3F
}

/// Check every pixel of the picture against `expected(x, y)`, with both renderers.
fn check_picture(setup: impl Fn() -> Nes, ctrl: u8, expected: impl Fn(usize, usize) -> u8, what: &str) {
    for fast in [true, false] {
        let mut nes = setup();
        nes.bus.ppu.fast_path = fast;
        render(&mut nes, ctrl);
        for y in 0..240 {
            for x in 0..256 {
                assert_eq!(pixel(&nes, x, y), expected(x, y), "{what} (fast path {fast}): pixel ({x}, {y})");
            }
        }
    }
}

#[test]
fn vertical_split() {
    // ExRAM row r holds tile r + 2; its attribute bytes are 0 (palette 0).
    let exram = |i: usize| if i < 0x3C0 { (i / 32) as u8 + 2 } else { 0 };
    // Normal tiles: tile 1 of bank 0. Split tiles: 4 KiB bank 5 (1 KiB bank 20 for tiles < 64).
    for (control, scroll) in [(0x80 | 8, 0u8), (0xC0 | 20, 0), (0x80 | 31, 21), (0xC0 | 3, 236)] {
        let setup = || {
            let mut nes = render_setup(CHR_BANKS, 1, exram, 0);
            write(&mut nes, 0x5200, control);
            write(&mut nes, 0x5201, scroll);
            write(&mut nes, 0x5202, 5);
            nes
        };
        let threshold = usize::from(control & 0x1F) * 8;
        let expected = |x: usize, y: usize| {
            let split = if control & 0x40 != 0 { x >= threshold } else { x < threshold };
            if split {
                // The split scrolls by itself and wraps at 240 like the PPU.
                let row = (usize::from(scroll) + y) % 240 / 8;
                tile_color(20, row + 2)
            } else {
                tile_color(0, 1)
            }
        };
        check_picture(setup, 0x00, expected, &format!("split ${control:02X} scroll {scroll}"));
    }
}

#[test]
fn split_attributes_come_from_exram() {
    // Rows 0-29 hold tile 1; the attribute bytes give each 32x32 area palette (area x + y) & 3.
    let exram = |i: usize| match i {
        0..0x3C0 => 1,
        _ => {
            let (ay, ax) = ((i - 0x3C0) / 8, (i - 0x3C0) % 8);
            (0..4).fold(0, |b, q| b | (((2 * ax + q % 2) + (2 * ay + q / 2)) as u8 & 3) << (2 * q))
        }
    };
    // Mode 0: the normal region keeps CIRAM's attributes (mode 1 would give it ExRAM's).
    let setup = || {
        let mut nes = render_setup(CHR_BANKS, 1, exram, 0);
        write(&mut nes, 0x5200, 0x80 | 31);
        write(&mut nes, 0x5202, 0);
        nes
    };
    let expected = |x: usize, y: usize| {
        if x < 31 * 8 { (((x / 16 + y / 16) & 3) * 4) as u8 + tile_color(0, 1) } else { tile_color(0, 1) }
    };
    check_picture(setup, 0x00, expected, "split attributes");
}

#[test]
fn extended_attributes() {
    // Each tile's ExRAM byte: palette = column % 4, 4 KiB bank = row % 4.
    let exram = |i: usize| ((i % 32 % 4) << 6 | (i / 32 % 4)) as u8;
    let expected = |x: usize, y: usize| ((x / 8 % 4) * 4) as u8 + tile_color(y / 8 % 4 * 4, 1);
    check_picture(|| render_setup(512, 1, exram, 1), 0x00, expected, "extended attributes");
    // $5130 supplies the bank bits above the six from ExRAM: 4 KiB bank 64 + n of 512 KiB.
    let setup = || {
        let mut nes = render_setup(512, 1, exram, 1);
        write(&mut nes, 0x5130, 1);
        nes
    };
    let expected = |x: usize, y: usize| ((x / 8 % 4) * 4) as u8 + tile_color((64 + y / 8 % 4) * 4, 1);
    check_picture(setup, 0x00, expected, "extended attributes with $5130");
}

#[test]
fn fill_mode() {
    let setup = || {
        let mut nes = render_setup(CHR_BANKS, 1, |_| 0, 0);
        write(&mut nes, 0x5105, 0xFF);
        write(&mut nes, 0x5106, 9);
        write(&mut nes, 0x5107, 2);
        nes
    };
    check_picture(setup, 0x00, |_, _| 8 + tile_color(0, 9), "fill mode");
}

#[test]
fn sprites_and_background_use_their_own_banks_with_8x16_sprites() {
    let setup = || {
        let mut nes = render_setup(CHR_BANKS, 1, |_| 0, 2);
        for i in 0..8 {
            write(&mut nes, 0x5120 + i, 40 + i as u8);
        }
        for i in 0..4 {
            write(&mut nes, 0x5128 + i, 60 + i as u8);
        }
        // One sprite at (100, 100): tile $10 (pattern table $0000), palette 0, in front.
        write(&mut nes, 0x2003, 0);
        for v in [99, 0x10, 0x00, 100] {
            write(&mut nes, 0x2004, v);
        }
        nes
    };
    let sprite = |x: usize, y: usize, tile16: bool| -> Option<u8> {
        if !(100..108).contains(&x) || !(100..116).contains(&y) {
            return None;
        }
        // 8x16: tiles $10 and $11; 8x8: tile $10 only.
        let tile = if tile16 {
            0x10 + (y - 100) / 8
        } else if y < 108 {
            0x10
        } else {
            return None;
        };
        Some(16 + tile_color(40, tile))
    };
    check_picture(setup, 0x20, |x, y| sprite(x, y, true).unwrap_or(tile_color(60, 1)), "8x16 sprites");
    check_picture(setup, 0x00, |x, y| sprite(x, y, false).unwrap_or(tile_color(40, 1)), "8x8 sprites");
}

// ---------------------------------------------------------------------- programs

/// Tiny 6502 assembler: raw opcodes plus labels for branches and jumps.
struct Asm {
    base: u16,
    code: Vec<u8>,
    labels: HashMap<&'static str, u16>,
    fixups: Vec<(usize, &'static str, bool)>,
}

impl Asm {
    fn new(base: u16) -> Self {
        Self { base, code: Vec::new(), labels: HashMap::new(), fixups: Vec::new() }
    }

    fn label(&mut self, name: &'static str) -> &mut Self {
        self.labels.insert(name, self.base + self.code.len() as u16);
        self
    }

    fn op(&mut self, bytes: &[u8]) -> &mut Self {
        self.code.extend_from_slice(bytes);
        self
    }

    fn abs(&mut self, opcode: u8, addr: u16) -> &mut Self {
        self.op(&[opcode, addr as u8, (addr >> 8) as u8])
    }

    /// Relative branch to `label`.
    fn branch(&mut self, opcode: u8, label: &'static str) -> &mut Self {
        self.fixups.push((self.code.len() + 1, label, true));
        self.op(&[opcode, 0])
    }

    /// JMP/JSR to `label`.
    fn jump(&mut self, opcode: u8, label: &'static str) -> &mut Self {
        self.fixups.push((self.code.len() + 1, label, false));
        self.op(&[opcode, 0, 0])
    }

    /// Skip the following code unless `flag` is set in the program's flags.
    fn if_flag(&mut self, flag: u8, skip_to: &'static str) -> &mut Self {
        self.abs(LDA_ABS, CFG + 4).op(&[AND_IMM, flag]).branch(BEQ, skip_to)
    }

    fn finish(mut self) -> (Vec<u8>, HashMap<&'static str, u16>) {
        for &(at, label, relative) in &self.fixups {
            let target = self.labels[label];
            if relative {
                let next = self.base + at as u16 + 1;
                let delta = target.wrapping_sub(next) as i16;
                assert!((-128..=127).contains(&delta), "branch to {label} out of range");
                self.code[at] = delta as u8;
            } else {
                self.code[at..at + 2].copy_from_slice(&target.to_le_bytes());
            }
        }
        (self.code, self.labels)
    }
}

const LDA_IMM: u8 = 0xA9;
const LDA_ABS: u8 = 0xAD;
const LDA_ZP: u8 = 0xA5;
const STA_ABS: u8 = 0x8D;
const STA_ABX: u8 = 0x9D;
const STA_ZP: u8 = 0x85;
const BIT_ABS: u8 = 0x2C;
const AND_IMM: u8 = 0x29;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// Program configuration at $FFF0: PPUCTRL, PPUMASK, IRQ target, ExRAM mode, flags.
const CFG: u16 = 0xFFF0;
/// Register table: (address low, address high, value) triples, ended by a high byte of 0.
const REGS: u16 = 0xFD00;

/// What the program does besides counting IRQs ($12) and frames ($11).
mod flag {
    /// Enable the scanline IRQ.
    pub const IRQ: u8 = 0x01;
    /// The IRQ handler moves the target 20 lines down (several IRQs per frame).
    pub const STEP: u8 = 0x02;
    /// The IRQ handler switches CHR banks of both sets.
    pub const CHR: u8 = 0x04;
    /// The IRQ handler changes the split's CHR bank and scroll.
    pub const SPLIT: u8 = 0x08;
    /// The IRQ handler turns rendering off for a few dozen dots.
    pub const BLIP: u8 = 0x10;
    /// The main loop polls $5204 into $0300-$03FF.
    pub const POLL: u8 = 0x20;
    /// The main loop writes ExRAM (which modes 0 and 1 only take while rendering).
    pub const EXRAM: u8 = 0x40;
    /// The NMI handler plays the pulses and the PCM channel, with PCM IRQs.
    pub const AUDIO: u8 = 0x80;
}

/// A program that sets the MMC5 up with `regs`, fills ExRAM, the nametables, the palette and
/// OAM, renders with `ctrl`/`mask` and an IRQ at line `target`. Returns the image and the
/// labels ("nmi", "irq", ...).
fn program(
    ctrl: u8,
    mask: u8,
    target: u8,
    exram_mode: u8,
    flags: u8,
    regs: &[(u16, u8)],
) -> (Vec<u8>, HashMap<&'static str, u16>) {
    let mut a = Asm::new(0xE000);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.op(&[LDA_IMM, 0x40]).abs(STA_ABS, 0x4017);
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    // Registers from the table.
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("regs").abs(0xBD, REGS + 1).branch(BEQ, "regs_done"); // LDA REGS+1,X
    a.op(&[STA_ZP, 0x01]).abs(0xBD, REGS).op(&[STA_ZP, 0x00]).abs(0xBD, REGS + 2);
    a.op(&[0xA0, 0x00, 0x91, 0x00, 0xE8, 0xE8, 0xE8]).jump(JMP, "regs"); // LDY #0 STA ($00),Y INX x3
    // ExRAM: four pages of different patterns, then the configured mode.
    a.label("regs_done").op(&[LDA_IMM, 2]).abs(STA_ABS, 0x5104).op(&[0xA2, 0x00]);
    a.label("exram").op(&[0x8A]).abs(STA_ABX, 0x5C00); // TXA
    a.op(&[0x49, 0x33]).abs(STA_ABX, 0x5D00); // EOR #$33
    a.op(&[0x69, 0x07]).abs(STA_ABX, 0x5E00); // ADC #7
    a.op(&[AND_IMM, 0xC7]).abs(STA_ABX, 0x5F00).op(&[0xE8]).branch(BNE, "exram");
    a.abs(LDA_ABS, CFG + 3).abs(STA_ABS, 0x5104);
    // Both CIRAM pages: tiles 0-63 in turn; palette n = n; OAM from $FE00.
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x08, 0xA2, 0x00]); // LDY #8 LDX #0
    a.label("nt").op(&[0x8A, AND_IMM, 0x3F]).abs(STA_ABS, 0x2007).op(&[0xE8]).branch(BNE, "nt");
    a.op(&[0x88]).branch(BNE, "nt"); // DEY
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006).op(&[0xA2, 0x00]);
    a.label("pal").abs(0x8E, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal"); // STX $2007 INX CPX #$20
    a.op(&[0xA2, 0x00]);
    a.label("oam").abs(0xBD, 0xFE00).abs(STA_ABX, 0x0200).op(&[0xE8]).branch(BNE, "oam");
    a.abs(LDA_ABS, CFG + 2).op(&[STA_ZP, 0x14]).abs(STA_ABS, 0x5203);
    a.if_flag(flag::IRQ, "no_irq").op(&[LDA_IMM, 0x80]).abs(STA_ABS, 0x5204);
    a.label("no_irq").abs(LDA_ABS, CFG).op(&[0x09, 0x80]).abs(STA_ABS, 0x2000); // ORA #$80
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI
    a.label("main").op(&[0xE6, 0x10]); // INC $10
    a.if_flag(flag::POLL, "no_poll").abs(LDA_ABS, 0x5204).op(&[0xA6, 0x10]).abs(STA_ABX, 0x0300); // LDX $10
    a.label("no_poll").if_flag(flag::EXRAM, "main").op(&[0xA6, 0x10, 0x8A]).abs(STA_ABX, 0x5C40);
    a.jump(JMP, "main");

    a.label("nmi").op(&[0x48, 0x8A, 0x48, 0xE6, 0x11]); // PHA TXA PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.abs(LDA_ABS, CFG).op(&[0x09, 0x80]).abs(STA_ABS, 0x2000);
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x2001);
    a.abs(LDA_ABS, CFG + 2).op(&[STA_ZP, 0x14]).abs(STA_ABS, 0x5203);
    a.if_flag(flag::AUDIO, "nmi_done");
    a.op(&[LDA_IMM, 0x03]).abs(STA_ABS, 0x5015);
    a.op(&[LDA_ZP, 0x11, AND_IMM, 0x3F, 0x09, 0x80]).abs(STA_ABS, 0x5000); // duty 2, decaying
    a.op(&[LDA_ZP, 0x11]).abs(STA_ABS, 0x5002).op(&[LDA_IMM, 0x08]).abs(STA_ABS, 0x5003);
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x5004);
    a.op(&[LDA_ZP, 0x11, 0x0A]).abs(STA_ABS, 0x5006).op(&[LDA_IMM, 0x11]).abs(STA_ABS, 0x5007); // ASL A
    a.op(&[LDA_ZP, 0x11, AND_IMM, 0x80]).abs(STA_ABS, 0x5010); // PCM IRQ on in odd halves
    a.op(&[LDA_ZP, 0x11, AND_IMM, 0x1F]).abs(STA_ABS, 0x5011); // 0 now and then: PCM IRQ
    a.label("nmi_done").op(&[0x68, 0xAA, 0x68, 0x40]); // PLA TAX PLA RTI

    a.label("irq").op(&[0x48, 0x8A, 0x48]);
    a.abs(LDA_ABS, 0x5204).op(&[STA_ZP, 0x13]).abs(LDA_ABS, 0x5010).op(&[0xE6, 0x12]); // INC $12
    a.if_flag(flag::STEP, "no_step").op(&[LDA_ZP, 0x14, 0x18, 0x69, 20, STA_ZP, 0x14]).abs(STA_ABS, 0x5203);
    a.label("no_step").if_flag(flag::CHR, "no_chr").op(&[LDA_ZP, 0x12]).abs(STA_ABS, 0x5120).abs(STA_ABS, 0x5128);
    a.label("no_chr").if_flag(flag::SPLIT, "no_split").op(&[LDA_ZP, 0x12]).abs(STA_ABS, 0x5202);
    a.op(&[0x0A]).abs(STA_ABS, 0x5201);
    a.label("no_split").if_flag(flag::BLIP, "irq_done").op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2001);
    a.op(&[0xEA; 6]).abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x2001);
    a.label("irq_done").op(&[0x68, 0xAA, 0x68, 0x40]);
    let (code, labels) = a.finish();

    let mut prg = idle_prg();
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let mut table: Vec<u8> = regs.iter().flat_map(|&(addr, v)| [addr as u8, (addr >> 8) as u8, v]).collect();
    table.extend_from_slice(&[0, 0, 0]);
    assert!(table.len() <= 0x100);
    prg[last + 0x1D00..][..table.len()].copy_from_slice(&table);
    // Sprites at $FE00: tiles of both parities (8x16 sprites mix the pattern tables).
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8 | if i & 4 != 0 { 0x40 } else { 0 }, (i * 13) as u8];
        prg[last + 0x1E00 + i * 4..][..4].copy_from_slice(&s);
    }
    prg[last + 0x1FF0..][..5].copy_from_slice(&[ctrl, mask, target, exram_mode, flags]);
    let vectors = [labels["nmi"], labels["reset"], labels["irq"]];
    for (i, v) in vectors.iter().enumerate() {
        prg[last + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    (image(&prg, CHR_BANKS, Ram::Ines { battery: false }), labels)
}

/// Registers every program starts with: PRG-RAM writable, 1 KiB CHR pages with distinct banks
/// in both sets, vertical mirroring.
fn base_regs() -> Vec<(u16, u8)> {
    let mut regs = vec![(0x5102, 2), (0x5103, 1), (0x5101, 3), (0x5105, 0x44)];
    regs.extend((0..12).map(|i| (0x5120 + i, 30 + i as u8)));
    regs
}

/// Frames the programs take to set up (ExRAM, nametables) and turn rendering on.
const SETUP_FRAMES: u64 = 6;

/// Run until the IRQ handler is entered in frame `frame` or later; returns (scanline, dot) of
/// the PPU at that moment.
fn first_irq_after(nes: &mut Nes, irq: u16, frame: u64) -> (u16, u16) {
    while nes.frame_count() < frame {
        nes.step();
    }
    for _ in 0..200_000 {
        nes.step();
        if nes.cpu.pc == irq {
            nes.bus.sync_ppu();
            return (nes.bus.ppu.scanline, nes.bus.ppu.dot);
        }
    }
    panic!("no IRQ");
}

#[test]
fn irq_fires_on_the_target_line() {
    // Lines start for the MMC5 at their attribute fetch at dot 3; line 0 starts the frame, so
    // target N raises the IRQ at dot 3 of line N. The handler is entered 7+ cycles later.
    for target in [1u8, 60, 239] {
        let (img, labels) = program(0x00, 0x1E, target, 2, flag::IRQ, &base_regs());
        let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
        let (line, dot) = first_irq_after(&mut nes, labels["irq"], SETUP_FRAMES);
        assert_eq!(line, u16::from(target));
        assert!((3 + 21..3 + 21 + 3 * 8).contains(&dot), "target {target}: dot {dot}");
    }
    // Lines past the last rendered one never come.
    let (img, _) = program(0x00, 0x1E, 240, 2, flag::IRQ, &base_regs());
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    for _ in 0..SETUP_FRAMES + 5 {
        nes.run_frame();
    }
    assert_eq!(nes.bus.peek(0x12), 0);
    // Moving the target down in the handler gives one IRQ every 20 lines.
    let (img, _) = program(0x00, 0x1E, 20, 2, flag::IRQ | flag::STEP, &base_regs());
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    for _ in 0..SETUP_FRAMES {
        nes.run_frame();
    }
    let before = nes.bus.peek(0x12);
    nes.run_frame();
    assert_eq!(nes.bus.peek(0x12).wrapping_sub(before), 11);
}

#[test]
fn irq_status_and_the_nmi_vector_fetch() {
    // IRQ disabled: the pending flag still rises at the target line, and the NMI vector fetch
    // clears it together with "in frame".
    let (img, labels) = program(0x00, 0x1E, 100, 2, 0, &base_regs());
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    let nmi = labels["nmi"];
    let run_to_line = |nes: &mut Nes, line: u16| loop {
        nes.step();
        nes.bus.sync_ppu();
        if nes.bus.ppu.scanline == line {
            break;
        }
    };
    while nes.frame_count() < SETUP_FRAMES {
        nes.step();
    }
    run_to_line(&mut nes, 50);
    assert_eq!(nes.bus.peek(0x5204), 0x40, "in frame, nothing pending");
    run_to_line(&mut nes, 150);
    assert_eq!(nes.bus.peek(0x5204), 0xC0, "pending without the enable");
    assert!(!nes.bus.mapper.irq_line());
    while nes.cpu.pc != nmi {
        nes.step();
    }
    assert_eq!(nes.bus.peek(0x5204), 0x00);
    // Reading $5204 acknowledges.
    run_to_line(&mut nes, 120);
    assert_eq!(read(&mut nes, 0x5204), 0xC0);
    assert_eq!(read(&mut nes, 0x5204), 0x40);
}

#[test]
fn in_frame_flag_follows_rendering() {
    // No NMI: only the PPU's reads (and $2001) move the flag.
    let mut nes = render_setup(CHR_BANKS, 1, |_| 0, 2);
    render(&mut nes, 0x00);
    let goto = |nes: &mut Nes, line: u16, dot: u16| {
        while !(nes.bus.ppu.scanline == line && nes.bus.ppu.dot >= dot) {
            nes.step();
            nes.bus.sync_ppu();
        }
    };
    let in_frame = |nes: &mut Nes| read(nes, 0x5204) & 0x40 != 0;
    goto(&mut nes, 100, 0);
    assert!(in_frame(&mut nes));
    goto(&mut nes, 240, 30);
    assert!(!in_frame(&mut nes), "the PPU stopped reading after line 239");
    goto(&mut nes, 261, 100);
    assert!(!in_frame(&mut nes), "the pre-render line does not start a frame");
    goto(&mut nes, 0, 10);
    assert!(in_frame(&mut nes), "line 0 starts the frame");
    // Rendering off leaves the frame at once; back on, the next line start begins a new one.
    goto(&mut nes, 100, 50);
    write(&mut nes, 0x2001, 0x00);
    assert!(!in_frame(&mut nes));
    write(&mut nes, 0x2001, 0x1E);
    goto(&mut nes, 101, 10);
    assert!(in_frame(&mut nes));
    assert_eq!(mmc5(&nes).state().scanline, 0);
    goto(&mut nes, 105, 10);
    assert_eq!(mmc5(&nes).state().scanline, 4);
}

#[test]
fn exram_writes_during_rendering() {
    // Mode 1: the main loop's writes land only while the PPU renders; the others store 0.
    let (img, _) = program(0x00, 0x1E, 0, 1, flag::EXRAM, &base_regs());
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    // The last 256 writes span the end of a frame, vblank and the start of the next frame.
    while nes.bus.ppu.scanline != 20 {
        nes.step();
        nes.bus.sync_ppu();
    }
    write(&mut nes, 0x5104, 2);
    let written: Vec<u8> = (0x5C40..0x5D40).map(|a| read(&mut nes, a)).collect();
    let kept = written.iter().enumerate().filter(|&(i, &v)| v == i as u8 && v != 0).count();
    let zeroed = written.iter().filter(|&&v| v == 0).count();
    assert_eq!(kept + zeroed, 256, "{written:02X?}");
    assert!(kept > 100 && zeroed > 30, "{kept} kept, {zeroed} zeroed");
}

/// Everything the program can observe, plus the picture.
fn observable(nes: &Nes) -> (Vec<u8>, Vec<u8>, Vec<u16>, String, u64) {
    let c = &nes.cpu;
    let regs = vec![c.a, c.x, c.y, c.s, c.p, c.pc as u8, (c.pc >> 8) as u8];
    let mut ram = nes.bus.arena.region_dump(Region::Ram);
    ram.extend(nes.bus.arena.region_dump(Region::PrgRam));
    (regs, ram, nes.frame_buffer().to_vec(), format!("{:?}", nes.bus.mapper.snapshot()), nes.cycles())
}

/// A program that uses the MMC5's features mid-frame (see [`program`]).
struct Variant {
    name: &'static str,
    ctrl: u8,
    mask: u8,
    target: u8,
    exram_mode: u8,
    flags: u8,
    /// Registers set on top of [`base_regs`].
    regs: Vec<(u16, u8)>,
}

impl Variant {
    fn cart(&self) -> Cartridge {
        let mut regs = base_regs();
        regs.extend_from_slice(&self.regs);
        let (img, _) = program(self.ctrl, self.mask, self.target, self.exram_mode, self.flags, &regs);
        Cartridge::from_bytes(&img).unwrap()
    }
}

fn variants() -> Vec<Variant> {
    use flag::*;
    let v = |name, ctrl, mask, target, exram_mode, flags, regs: &[(u16, u8)]| Variant {
        name,
        ctrl,
        mask,
        target,
        exram_mode,
        flags,
        regs: regs.to_vec(),
    };
    vec![
        v("IRQ at line 60", 0x00, 0x1E, 60, 2, IRQ | CHR, &[]),
        v("IRQ every 20 lines", 0x08, 0x1E, 20, 2, IRQ | STEP | CHR, &[]),
        v("8x16 sprites, extended attributes", 0x20, 0x1E, 100, 1, IRQ | CHR, &[(0x5130, 1)]),
        v("8x16 sprites, 2 KiB pages", 0x30, 0x1E, 33, 2, IRQ | STEP | CHR, &[(0x5101, 2)]),
        v("left split", 0x00, 0x1E, 40, 0, IRQ | STEP | SPLIT, &[(0x5200, 0x88), (0x5201, 0x0D), (0x5202, 3)]),
        v(
            "right split over ExRAM and fill nametables",
            0x10,
            0x1E,
            90,
            1,
            IRQ | SPLIT | CHR,
            &[(0x5200, 0xD2), (0x5105, 0xE4), (0x5106, 0x21), (0x5107, 1)],
        ),
        v("rendering blips", 0x00, 0x1E, 30, 2, IRQ | STEP | BLIP | CHR, &[]),
        v("8x16 sprites with rendering blips", 0x20, 0x1E, 7, 1, IRQ | STEP | BLIP | CHR, &[]),
        v("polling $5204", 0x00, 0x1E, 77, 2, POLL, &[]),
        v("ExRAM writes while rendering", 0x00, 0x1E, 50, 1, EXRAM | IRQ | STEP, &[]),
        v("ExRAM writes in CPU RAM mode", 0x00, 0x1E, 50, 2, EXRAM | IRQ | STEP | CHR, &[]),
        v("audio and PCM IRQs", 0x00, 0x1E, 200, 2, AUDIO | IRQ | CHR, &[]),
        v("background only", 0x00, 0x0A, 120, 1, IRQ | STEP | CHR | SPLIT, &[(0x5200, 0x90)]),
    ]
}

/// Run `cart` with the PPU forecasting the IRQ and with the PPU caught up at every dot; both
/// must behave identically.
fn compare_with_lockstep(cart: &Cartridge, region: Option<ConsoleRegion>, frames: u64, what: &str) -> u32 {
    let config = NesConfig { region, ..NesConfig::default() };
    let mut fast = Nes::with_config(cart, config).unwrap();
    let mut slow = Nes::with_config(cart, config).unwrap();
    slow.bus.set_ppu_lockstep(true);
    for frame in 0..frames {
        fast.run_frame();
        slow.run_frame();
        let (a, b) = (observable(&fast), observable(&slow));
        assert!(a.4 == b.4 && a.0 == b.0, "{what}: frame {frame}: CPU differs");
        assert!(a.1 == b.1, "{what}: frame {frame}: RAM differs");
        assert!(a.3 == b.3, "{what}: frame {frame}: mapper differs\n{}\n{}", a.3, b.3);
        assert!(a.2 == b.2, "{what}: frame {frame}: pixels differ");
    }
    u32::from(fast.bus.peek(0x12))
}

#[test]
fn irq_forecasts_match_a_lockstep_ppu() {
    let mut irqs = 0;
    for v in variants() {
        irqs += compare_with_lockstep(&v.cart(), None, 16, v.name);
    }
    assert!(irqs > 500, "the programs should take IRQs ({irqs})");
    compare_with_lockstep(&variants()[1].cart(), Some(ConsoleRegion::Pal), 16, "PAL");
}

#[test]
fn batched_lines_match_dot_by_dot_rendering() {
    for v in variants() {
        let cart = v.cart();
        let mut fast = Nes::new(&cart).unwrap();
        let mut slow = Nes::new(&cart).unwrap();
        slow.bus.ppu.fast_path = false;
        for frame in 0..16 {
            fast.run_frame();
            slow.run_frame();
            // $2002 reads may leave the batched PPU behind (it catches up when that matters).
            fast.bus.sync_ppu();
            slow.bus.sync_ppu();
            assert!(fast.frame_buffer() == slow.frame_buffer(), "{}: frame {frame}: pixels differ", v.name);
            assert!(fast.save_state() == slow.save_state(), "{}: frame {frame}: state differs", v.name);
        }
    }
}

#[test]
fn save_state_restores_everything() {
    let cart = variants()[4].cart();
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..5 {
        nes.run_frame();
    }
    for _ in 0..3000 {
        nes.step(); // mid-frame
    }
    let state = nes.save_state();
    let snap = nes.bus.mapper.snapshot();
    let run = |nes: &mut Nes| {
        for _ in 0..3 {
            nes.run_frame();
        }
        observable(nes)
    };
    let expected = run(&mut nes);
    let mut other = Nes::new(&cart).unwrap();
    other.load_state(&state).unwrap();
    assert_eq!(other.bus.mapper.snapshot(), snap);
    assert!(run(&mut other) == expected, "the restored console runs differently");
}

#[test]
fn audio_channels_play() {
    let energy = |flags: u8| {
        let (img, _) = program(0x00, 0x1E, 0, 2, flags, &base_regs());
        let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
        for _ in 0..40 {
            nes.run_frame();
        }
        let samples = nes.take_audio();
        samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32
    };
    let (silent, playing) = (energy(0), energy(flag::AUDIO));
    assert!(silent < 1e-6, "no sound without audio writes ({silent})");
    assert!(playing > 1e-4, "the MMC5 channels should be heard ({playing})");
}

#[test]
fn reset_button_resets_registers() {
    let mut nes = idle_nes(Ram::Ines { battery: false });
    enable_ram_writes(&mut nes);
    for (addr, v) in
        [(0x5100, 1), (0x5104, 1), (0x5117, 0x02), (0x5130, 3), (0x5200, 0x85), (0x5204, 0x80), (0x5106, 9)]
    {
        write(&mut nes, addr, v);
    }
    nes.reset();
    let s = mmc5(&nes).state();
    assert_eq!((s.prg_mode, s.prg_ram_protect, s.exram_mode, s.prg_banks[4]), (3, [1, 2], 3, 0xFF));
    assert_eq!((s.chr_upper, s.split_control, s.irq_enabled), (0, 0, false));
    assert_eq!(s.fill_tile, 9, "registers without a reset value keep theirs");
    assert_eq!(nes.bus.arena.access(0x6000), Access::Read);
    assert_eq!(nes.cpu.pc, 0xE001, "the CPU restarts from the fixed last bank");
}
