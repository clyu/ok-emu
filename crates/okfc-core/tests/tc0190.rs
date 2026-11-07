//! Mappers 33 and 48 (Taito TC0190 and TC0690): PRG and CHR bank switching, the fixed banks,
//! the register mirrors, the mirroring bit of each chip, header checks, CHR-RAM, save states,
//! mid-frame switches of the CHR banks and the mirroring rendered in batches like dot by dot,
//! and the TC0690's scanline IRQ: its inverted latch, its delay after an MMC3's, and its
//! forecasts against a PPU caught up at every dot, using synthetic cartridges.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::clock::ConsoleRegion;
use okfc_core::mapper::tc0190::IRQ_DELAY_DOTS;
use okfc_core::mapper::{Mapper, Nametable};
use okfc_core::system::NesConfig;

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// NES 2.0 image of `mapper`, with the header's mirroring bit set to horizontal (which the
/// board ignores). Without `chr`, the board has 32 KiB of CHR-RAM.
fn image(mapper: u16, prg: &[u8], chr: &[u8]) -> Vec<u8> {
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let (flags6, flags7) = ((mapper as u8 & 0x0F) << 4, mapper as u8 & 0xF0 | 0x08);
    let chr_ram = if chr.is_empty() { 0x09 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, flags6, flags7, 0, 0, 0, chr_ram];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

fn cart(prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(33, prg, chr)).unwrap()
}

/// `banks` 8 KiB banks, each starting with its number followed by a routine `INC $0300+bank;
/// RTS` at offset 1. The last bank, fixed at $E000, holds `code` at $E000 and vectors: reset
/// to $E000, NMI and IRQ to an RTI placed after `code`.
fn prg(banks: usize, code: &[u8]) -> Vec<u8> {
    let rti = 0xE000 + code.len() as u16;
    let mut prg = vec![0xEA; banks * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        bank[..5].copy_from_slice(&[b as u8, 0xEE, b as u8, 0x03, 0x60]);
    }
    let fixed = &mut prg[(banks - 1) * 0x2000..];
    fixed[..code.len()].copy_from_slice(code);
    fixed[usize::from(rti) - 0xE000] = 0x40;
    let [lo, hi] = rti.to_le_bytes();
    fixed[0x1FFA..].copy_from_slice(&[lo, hi, 0x00, 0xE0, lo, hi]);
    prg
}

/// `banks` 1 KiB CHR-ROM banks, each holding its number (low byte, then high byte) at its
/// start and a pattern of its own elsewhere.
fn chr(banks: usize) -> Vec<u8> {
    (0..banks * 0x400)
        .map(|i| {
            let bank = i / 0x400;
            match i % 0x400 {
                0 => bank as u8,
                1 => (bank >> 8) as u8,
                _ => (i as u32).wrapping_mul(37) as u8 ^ (bank as u8).wrapping_mul(11),
            }
        })
        .collect()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

/// The PRG bank markers at $8000, $A000, $C000 and $E000 (the last bank holds code at $E000).
fn prg_windows(nes: &Nes) -> [u8; 3] {
    [0x8000, 0xA000, 0xC000].map(|a| nes.bus.peek(a))
}

/// The 1 KiB CHR bank shown in each window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u16; 8] {
    std::array::from_fn(|w| {
        let base = w as u16 * 0x400;
        u16::from_le_bytes([nes.bus.mapper.ppu_peek(base), nes.bus.mapper.ppu_peek(base + 1)])
    })
}

/// The CIRAM pages of the four nametables.
fn nametables(m: &Mapper) -> [u8; 4] {
    std::array::from_fn(|t| match m.nametable(t as u16) {
        Nametable::Ciram(page) => page,
        Nametable::Board => panic!("nametable {t} on the board"),
    })
}

#[test]
fn registers_select_the_banks() {
    let mut nes = Nes::new(&cart(&prg(16, &[]), &chr(256))).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (33, "Taito TC0190"));
    assert_eq!(prg_windows(&nes), [0, 1, 14], "power-on PRG banks");
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on CHR banks");
    write(&mut nes, 0x8000, 5);
    write(&mut nes, 0x8001, 9);
    assert_eq!(prg_windows(&nes), [5, 9, 14]);
    // 2 KiB banks count in 2 KiB units, odd ones included.
    write(&mut nes, 0x8002, 3);
    write(&mut nes, 0x8003, 0x7F);
    for (i, b) in [0x21, 0x42, 0x63, 0xFF].into_iter().enumerate() {
        write(&mut nes, 0xA000 + i as u16, b);
    }
    assert_eq!(chr_windows(&nes), [6, 7, 0xFE, 0xFF, 0x21, 0x42, 0x63, 0xFF]);
    // PRG bank bits beyond the image's size wrap, and bits 6-7 of $8001 do not count.
    write(&mut nes, 0x8001, 0xD3);
    assert_eq!(prg_windows(&nes), [5, 3, 14]);
}

#[test]
fn registers_repeat_every_four_bytes_below_c000() {
    let mut nes = Nes::new(&cart(&prg(16, &[]), &chr(256))).unwrap();
    write(&mut nes, 0x9FFC, 7);
    write(&mut nes, 0x8FF5, 8);
    write(&mut nes, 0x9006, 10);
    write(&mut nes, 0x800B, 11);
    write(&mut nes, 0xBFFC, 0x30);
    write(&mut nes, 0xA555, 0x31);
    write(&mut nes, 0xB0FE, 0x32);
    write(&mut nes, 0xBFFF, 0x33);
    assert_eq!(prg_windows(&nes), [7, 8, 14]);
    assert_eq!(chr_windows(&nes), [20, 21, 22, 23, 0x30, 0x31, 0x32, 0x33]);
    // $C000-$FFFF holds no register, and neither does $6000-$7FFF.
    let before = (prg_windows(&nes), chr_windows(&nes), nes.bus.mapper.mirroring());
    for addr in [0xC000, 0xC001, 0xC002, 0xC003, 0xE000, 0xE001, 0xE002, 0xE003, 0xFFFC, 0x6000, 0x7FFF] {
        write(&mut nes, addr, 0x55);
    }
    assert_eq!((prg_windows(&nes), chr_windows(&nes), nes.bus.mapper.mirroring()), before);
}

#[test]
fn mirroring_follows_bit_6_of_8000() {
    let mut nes = Nes::new(&cart(&prg(8, &[]), &chr(256))).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical, "power-on; the header's is ignored");
    assert_eq!(nametables(&nes.bus.mapper), [0, 1, 0, 1]);
    write(&mut nes, 0x8000, 0x42);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    assert_eq!(nametables(&nes.bus.mapper), [0, 0, 1, 1]);
    assert_eq!(prg_windows(&nes)[0], 2, "bit 6 is not a bank bit");
    write(&mut nes, 0x8000, 0x83);
    assert_eq!((nes.bus.mapper.mirroring(), prg_windows(&nes)[0]), (Mirroring::Vertical, 3));
    // $8001 has no mirroring bit.
    write(&mut nes, 0x8001, 0x40);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
}

#[test]
fn chr_reaches_512_kib_through_the_2_kib_banks() {
    let mut nes = Nes::new(&cart(&prg(8, &[]), &chr(512))).unwrap();
    write(&mut nes, 0x8002, 0xFF);
    write(&mut nes, 0x8003, 0x80);
    write(&mut nes, 0xA000, 0xFF);
    assert_eq!(chr_windows(&nes)[..5], [510, 511, 256, 257, 255], "1 KiB banks stay in the first 256 KiB");
    // Smaller memories wrap.
    let mut small = Nes::new(&cart(&prg(8, &[]), &chr(128))).unwrap();
    write(&mut small, 0x8002, 0x41);
    write(&mut small, 0xA003, 0x85);
    assert_eq!((chr_windows(&small)[0], chr_windows(&small)[7]), (2, 5));
}

/// A program at $E000 that, for each bank X below `banks - 2`, selects X at $8000 and X + 1
/// at $A000, stores the markers of $8000 and $A000 at $0320+X and $0340+X, calls the routine
/// of each (which counts at $0300+bank) and stores the CHR marker of PPU $1C00 after
/// selecting 1 KiB CHR bank X there, read through $2007, at $0360+X. It ends looping at the
/// address it returns.
fn walk(banks: usize) -> (Vec<u8>, u16) {
    let mut a = Vec::new();
    let here = |a: &Vec<u8>| 0xE000 + a.len() as u16;
    let branch = |a: &mut Vec<u8>, op: u8, target: u16| {
        let next = 0xE000 + a.len() as u16 + 2;
        a.extend([op, target.wrapping_sub(next) as u8]);
    };
    a.extend([0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.extend([0xA9, 0x00, 0x8D, 0x00, 0x20, 0x8D, 0x01, 0x20]);
    for _ in 0..2 {
        let vbl = here(&a);
        a.extend([0x2C, 0x02, 0x20]); // BIT $2002
        branch(&mut a, BPL, vbl);
    }
    a.extend([0xA2, 0x00]); // LDX #$00
    let step = here(&a);
    a.extend([0x8E, 0x00, 0x80, 0xE8, 0x8E, 0x01, 0x80, 0xCA]); // STX $8000 INX STX $8001 DEX
    a.extend([0xAD, 0x00, 0x80, 0x9D, 0x20, 0x03]); // LDA $8000 STA $0320,X
    a.extend([0xAD, 0x00, 0xA0, 0x9D, 0x40, 0x03]); // LDA $A000 STA $0340,X
    a.extend([0x20, 0x01, 0x80, 0x20, 0x01, 0xA0]); // JSR $8001 JSR $A001
    a.extend([0x8E, 0x03, 0xA0]); // STX $A003
    a.extend([0xA9, 0x1C, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]); // PPU address $1C00
    a.extend([0xAD, 0x07, 0x20, 0xAD, 0x07, 0x20, 0x9D, 0x60, 0x03]); // LDA $2007 x2 STA $0360,X
    a.extend([0xE8, 0xE0, banks as u8 - 2]); // INX CPX #banks-2
    branch(&mut a, BNE, step);
    let end = here(&a);
    let [lo, hi] = end.to_le_bytes();
    a.extend([0x4C, lo, hi]);
    (prg(banks, &a), end)
}

#[test]
fn program_switches_banks_and_runs_them() {
    const BANKS: usize = 16;
    let (prg, end) = walk(BANKS);
    let mut nes = Nes::new(&cart(&prg, &chr(32))).unwrap();
    for _ in 0..100_000 {
        if nes.cpu.pc == end {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, end, "program did not finish");
    for b in 0..BANKS as u16 - 2 {
        assert_eq!(nes.bus.peek(0x0320 + b), b as u8, "PRG bank marker {b} at $8000");
        assert_eq!(nes.bus.peek(0x0340 + b), b as u8 + 1, "PRG bank marker {} at $A000", b + 1);
        assert_eq!(nes.bus.peek(0x0360 + b), b as u8, "CHR bank {b}");
    }
    // Each bank's routine ran once from $8000 and once from $A000, but the first's and the
    // last's only once.
    let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
    let mut expected = vec![2; BANKS];
    (expected[0], expected[BANKS - 2], expected[BANKS - 1]) = (1, 1, 0);
    assert_eq!(counts, expected);
}

#[test]
fn unsupported_headers_are_rejected() {
    // PRG-ROM: powers of two from 16 to 512 KiB.
    for units in [1usize, 2, 8, 32] {
        assert!(Mapper::new(&cart(&vec![0; units * 0x4000], &chr(8))).is_ok(), "{} KiB", units * 16);
    }
    for units in [3usize, 6, 64] {
        let err = Mapper::new(&cart(&vec![0; units * 0x4000], &chr(8))).unwrap_err();
        assert!(err.to_string().contains("mapper 33 PRG-ROM"), "{} KiB: {err}", units * 16);
    }
    // CHR: up to 512 KiB.
    let err = Mapper::new(&cart(&prg(8, &[]), &chr(1024))).unwrap_err();
    assert!(err.to_string().contains("mapper 33 CHR"), "1 MiB: {err}");
    // The same for mapper 48.
    assert!(Mapper::new(&cart48(&prg(64, &[]), &chr(512))).is_ok(), "512 KiB");
    let err = Mapper::new(&cart48(&vec![0; 3 * 0x4000], &chr(8))).unwrap_err();
    assert!(err.to_string().contains("mapper 48 PRG-ROM"), "48 KiB: {err}");
    let err = Mapper::new(&cart48(&prg(8, &[]), &chr(1024))).unwrap_err();
    assert!(err.to_string().contains("mapper 48 CHR"), "1 MiB: {err}");
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = Nes::new(&cart(&prg(8, &[]), &[])).unwrap();
    assert_eq!(nes.bus.mapper.chr_len(), 0x8000);
    for bank in 0..16u8 {
        write(&mut nes, 0x8002, bank);
        nes.bus.mapper.ppu_write(0x0410, 0x40 | bank);
    }
    for bank in 0..16 {
        assert_eq!(nes.bus.mapper.chr_peek(bank * 0x800 + 0x410), 0x40 | bank as u8);
    }
    write(&mut nes, 0xA002, 0x13);
    nes.bus.mapper.ppu_write(0x1810, 0xA5);
    let state = nes.save_state();
    nes.bus.mapper.ppu_write(0x1810, 0xEE);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.ppu_peek(0x1810), 0xA5, "CHR-RAM and bank restored");
    assert_eq!(nes.bus.mapper.chr_peek(0x13 * 0x400 + 0x10), 0xA5);
}

#[test]
fn save_state_restores_the_registers() {
    let mut nes = Nes::new(&cart(&prg(16, &[]), &chr(256))).unwrap();
    let regs: [(u16, u8); 8] =
        [(0x8000, 0x43), (0x8001, 4), (0x8002, 9), (0x8003, 10), (0xA000, 1), (0xA001, 2), (0xA002, 3), (0xA003, 4)];
    for (addr, value) in regs {
        write(&mut nes, addr, value);
    }
    let state = nes.save_state();
    for (addr, _) in regs {
        write(&mut nes, addr, 0x0C);
    }
    assert_eq!((prg_windows(&nes), nes.bus.mapper.mirroring()), ([12, 12, 14], Mirroring::Vertical));
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [3, 4, 14]);
    assert_eq!(chr_windows(&nes), [18, 19, 20, 21, 1, 2, 3, 4]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    assert_eq!(nes.bus.read_access(0xA001), 0xEE, "PRG mapping restored");
    nes.power_on();
    assert_eq!((prg_windows(&nes), nes.bus.mapper.mirroring()), ([0, 1, 14], Mirroring::Vertical));
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
}

// ---------------------------------------------------------------------- rendering

const RED: u8 = 0x16;
const GREEN: u8 = 0x2A;

/// A program that fills CIRAM page 0 with tile $00 in palette 0 (red) and page 1 with tile
/// $FF in palette 3 (green), scrolls by half a screen so that the left half shows nametable
/// $2000 and the right half $2400, turns the background on (from $0000) and sprites off, and
/// then writes the registers from a table in a loop of varying length, so that the switches
/// of the mirroring and the CHR banks land anywhere in the lines. PRG switches change the
/// routine it calls (which counts at $0300+bank).
fn render_program(mirroring_reg: u16) -> Vec<u8> {
    let mut a = Vec::new();
    let here = |a: &Vec<u8>| 0xE000 + a.len() as u16;
    let branch = |a: &mut Vec<u8>, op: u8, target: u16| {
        let next = 0xE000 + a.len() as u16 + 2;
        a.extend([op, target.wrapping_sub(next) as u8]);
    };
    a.extend([0x78, 0xD8, 0xA2, 0xFF, 0x9A]);
    a.extend([0xA9, 0x00, 0x8D, 0x00, 0x20, 0x8D, 0x01, 0x20]);
    for _ in 0..2 {
        let vbl = here(&a);
        a.extend([0x2C, 0x02, 0x20]);
        branch(&mut a, BPL, vbl);
    }
    // 32 bytes from $FC00 to the palettes.
    a.extend([0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, 0xA2, 0x00]);
    let copy = here(&a);
    a.extend([0xBD, 0x00, 0xFC, 0x8D, 0x07, 0x20, 0xE8, 0xE0, 0x20]);
    branch(&mut a, BNE, copy);
    // Vertical mirroring: $2000 is page 0, $2400 page 1.
    let [reg_lo, reg_hi] = mirroring_reg.to_le_bytes();
    a.extend([0xA9, 0x00, 0x8D, reg_lo, reg_hi]);
    for (nametable, fill) in [(0x24u8, 0xFFu8), (0x20, 0x00)] {
        a.extend([0xA9, nametable, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]);
        a.extend([0xA9, fill, 0xA2, 0x00, 0xA0, 0x04]);
        let fill = here(&a);
        a.extend([0x8D, 0x07, 0x20, 0xE8]);
        branch(&mut a, BNE, fill);
        a.push(0x88);
        branch(&mut a, BNE, fill);
    }
    a.extend([0xA9, 0x80, 0x8D, 0x05, 0x20, 0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20]);
    a.extend([0xA9, 0x0A, 0x8D, 0x01, 0x20]);
    let main = here(&a);
    // INX TXA AND #$1F TAY: the next entry of the tables at $FD00 (register low bytes), $FD20
    // (high bytes) and $FD40 (values), written with STA ($00),Y.
    a.extend([0xE8, 0x8A, 0x29, 0x1F, 0xA8]);
    a.extend([0xB9, 0x00, 0xFD, 0x85, 0x00, 0xB9, 0x20, 0xFD, 0x85, 0x01]); // pointer
    a.extend([0xB9, 0x40, 0xFD, 0xA0, 0x00, 0x91, 0x00]); // LDA $FD40,Y LDY #0 STA ($00),Y
    a.extend([0x20, 0x01, 0x80]); // JSR $8001
    a.extend([0x8A, 0x29, 0x1F, 0xA8, 0xC8]); // TXA AND #$1F TAY INY: wait 1-32 rounds
    let delay = here(&a);
    a.push(0x88);
    branch(&mut a, BNE, delay);
    let [lo, hi] = main.to_le_bytes();
    a.extend([0x4C, lo, hi]);

    let mut prg = prg(8, &a);
    let fixed = &mut prg[7 * 0x2000..];
    for p in 0..8 {
        let color = if p % 4 == 3 { GREEN } else { RED };
        fixed[0x1C00 + 4 * p..][..4].copy_from_slice(&[0x0F, color, color, color]);
    }
    // Every eighth write switches the mirroring (bit 6 of `mirroring_reg`) and the PRG bank
    // at $8000 (0-3, with the mirroring on mapper 33); the CHR banks of both pattern tables go
    // round.
    let prg_reg = if mirroring_reg == 0x8000 { 0x8001 } else { 0x8000 };
    let regs = [mirroring_reg, prg_reg, 0x8002, 0x8003, 0xA000, 0xA001, 0xA002, 0xA003];
    for i in 0..32u8 {
        let reg = regs[usize::from(i) % 8];
        let (bank, horizontal) = (i >> 3 & 3, (i >> 3 & 1) << 6);
        let value = match reg {
            _ if reg == mirroring_reg && reg == 0x8000 => horizontal | bank,
            _ if reg == mirroring_reg => horizontal,
            0x8000 => bank,
            _ => i.wrapping_mul(7) & 0x1F,
        };
        let [lo, hi] = reg.to_le_bytes();
        (fixed[0x1D00 + usize::from(i)], fixed[0x1D20 + usize::from(i)], fixed[0x1D40 + usize::from(i)]) =
            (lo, hi, value);
    }
    prg
}

/// Run `cart` with the batched PPU, dot by dot, and caught up at every dot; the pictures and
/// the states must match. Returns the batched console.
fn render_like_dot_by_dot(cart: &Cartridge, what: &str) -> Nes {
    let mut fast = Nes::new(cart).unwrap();
    let mut dots = Nes::new(cart).unwrap();
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switches the CHR banks or the mirroring without
    // catching the PPU up first would show here.
    let mut lockstep = Nes::new(cart).unwrap();
    lockstep.bus.set_ppu_lockstep(true);
    for frame in 0..8 {
        fast.run_frame();
        dots.run_frame();
        lockstep.run_frame();
        // $2002 reads may leave the batched PPU behind (it catches up when that matters).
        fast.bus.sync_ppu();
        dots.bus.sync_ppu();
        assert!(fast.frame_buffer() == dots.frame_buffer(), "{what}: frame {frame}: pixels differ (dots)");
        assert!(fast.frame_buffer() == lockstep.frame_buffer(), "{what}: frame {frame}: pixels differ (lockstep)");
        assert!(fast.save_state() == dots.save_state(), "{what}: frame {frame}: state differs");
    }
    fast
}

#[test]
fn mid_frame_switches_render_like_dot_by_dot() {
    for (mapper, mirroring_reg) in [(33, 0x8000), (48, 0xE000)] {
        let what = format!("mapper {mapper}");
        let cart = Cartridge::from_bytes(&image(mapper, &render_program(mirroring_reg), &chr(32))).unwrap();
        let nes = render_like_dot_by_dot(&cart, &what);
        for b in 0..4 {
            assert!(nes.bus.peek(0x0300 + b) != 0, "{what}: the loop ran in bank {b}");
        }
        // Lines in page 0 only (horizontal) and lines showing page 1 (vertical).
        let lines: Vec<(bool, bool)> = nes
            .frame_buffer()
            .chunks(256)
            .map(|line| (line.iter().any(|&p| p as u8 & 0x3F == RED), line.iter().any(|&p| p as u8 & 0x3F == GREEN)))
            .collect();
        assert!(lines.iter().any(|&(red, green)| red && !green), "{what}: no page 0 line");
        assert!(lines.iter().filter(|&&(_, green)| green).count() > 50, "{what}: few page 1 lines");
    }
}

// ---------------------------------------------------------------------- mapper 48

fn cart48(prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(48, prg, chr)).unwrap()
}

#[test]
fn tc0690_moves_the_mirroring_bit_to_e000() {
    let mut nes = Nes::new(&cart48(&prg(16, &[]), &chr(256))).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (48, "Taito TC0690"));
    assert_eq!((prg_windows(&nes), nes.bus.mapper.mirroring()), ([0, 1, 14], Mirroring::Vertical));
    write(&mut nes, 0x8000, 0x45);
    assert_eq!((prg_windows(&nes), nes.bus.mapper.mirroring()), ([5, 1, 14], Mirroring::Vertical));
    write(&mut nes, 0xE000, 0x40);
    assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), (Mirroring::Horizontal, [0, 0, 1, 1]));
    // $E001-$E003 are not the mirroring register; $FFFC is.
    for addr in [0xE001, 0xE002, 0xE003, 0xFFFD] {
        write(&mut nes, addr, 0x00);
    }
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    write(&mut nes, 0xFFFC, 0xBF);
    assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), (Mirroring::Vertical, [0, 1, 0, 1]));
    // The banking registers are the TC0190's.
    write(&mut nes, 0x9FFD, 9);
    write(&mut nes, 0x8002, 3);
    write(&mut nes, 0x8007, 0x7F);
    for (i, b) in [0x21, 0x42, 0x63, 0xFF].into_iter().enumerate() {
        write(&mut nes, 0xB000 + i as u16, b);
    }
    assert_eq!(prg_windows(&nes), [5, 9, 14]);
    assert_eq!(chr_windows(&nes), [6, 7, 0xFE, 0xFF, 0x21, 0x42, 0x63, 0xFF]);
    assert!(!nes.bus.mapper.irq_line());
}

#[test]
fn latch_is_written_inverted() {
    let mut nes = Nes::new(&cart48(&prg(8, &[]), &chr(32))).unwrap();
    let latch = |nes: &Nes| match &nes.bus.mapper {
        Mapper::Tc0190(m) => m.irq().latch,
        _ => unreachable!(),
    };
    write(&mut nes, 0xC000, 0xFA);
    assert_eq!(latch(&nes), 5);
    write(&mut nes, 0xDFFC, 0x00);
    assert_eq!(latch(&nes), 0xFF, "$DFFC is $C000");
    // Mapper 33 has no IRQ registers.
    let mut nes = Nes::new(&cart(&prg(8, &[]), &chr(32))).unwrap();
    write(&mut nes, 0xC000, 0xFA);
    assert_eq!(latch(&nes), 0);
}

// ---------------------------------------------------------------------- IRQ program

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

    /// JMP to `label`.
    fn jump(&mut self, label: &'static str) -> &mut Self {
        self.fixups.push((self.code.len() + 1, label, false));
        self.op(&[0x4C, 0, 0])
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
const STA_ABS: u8 = 0x8D;
const BIT_ABS: u8 = 0x2C;
const AND_IMM: u8 = 0x29;
const BEQ: u8 = 0xF0;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler turns rendering off for a few dozen dots.
    pub const RENDER_BLIP: u8 = 0x01;
    /// The NMI handler writes a palette entry through $2006/$2007 (moves A12 in vblank).
    pub const PALETTE: u8 = 0x02;
    /// The IRQ handler switches the CHR bank at $1000 (makes the picture depend on the IRQ
    /// timing).
    pub const CHR: u8 = 0x04;
    /// The main loop switches the PRG bank at $8000 and reads from it.
    pub const PRG: u8 = 0x08;
}

/// A mapper 48 program that renders with `ctrl`/`mask`, reloads the IRQ counter in vblank so
/// that it counts like an MMC3 reloaded with `latch` (it writes `latch` inverted), and
/// acknowledges and re-enables the IRQ in its handler (counting IRQs at $12). Returns the
/// cartridge and the IRQ handler address.
fn irq_program(ctrl: u8, mask: u8, latch: u8, flags: u8) -> (Cartridge, u16) {
    const CFG: u16 = 0xFFF0; // ctrl, mask, latch as written, flags
    let mut a = Asm::new(0xE000);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.op(&[LDA_IMM, 0x40]).abs(STA_ABS, 0x4017); // no APU frame IRQ
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("copy").abs(0xBD, 0xFE00).abs(0x9D, 0x0200).op(&[0xE8]).branch(BNE, "copy"); // OAM table
    a.abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0xC000).abs(STA_ABS, 0xC001).abs(STA_ABS, 0xC002);
    a.abs(LDA_ABS, CFG).op(&[0x09, 0x80]).abs(STA_ABS, 0x2000); // ORA #$80: NMI on
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI
    a.label("main").op(&[0xE6, 0x10]); // INC $10
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PRG]).branch(BEQ, "main");
    a.op(&[0xA5, 0x10, AND_IMM, 3]).abs(STA_ABS, 0x8000); // LDA $10 AND #3
    a.abs(LDA_ABS, 0x8000).abs(STA_ABS, 0x0300);
    a.jump("main");

    a.label("nmi").op(&[0x48, 0xE6, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PALETTE]).branch(BEQ, "no_palette");
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0x00]).abs(STA_ABS, 0x2006);
    a.op(&[0xA5, 0x11]).abs(STA_ABS, 0x2007); // LDA $11
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0x00]).abs(STA_ABS, 0x2006);
    a.label("no_palette").op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.abs(LDA_ABS, CFG).op(&[0x09, 0x80]).abs(STA_ABS, 0x2000);
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x2001);
    a.abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0xC000).abs(STA_ABS, 0xC001).abs(STA_ABS, 0xC002);
    a.op(&[0x68, 0x40]); // PLA RTI

    a.label("irq").op(&[0x48]).abs(STA_ABS, 0xC003).abs(STA_ABS, 0xC002).op(&[0xE6, 0x12]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::CHR]).branch(BEQ, "no_chr");
    a.op(&[0xA5, 0x12]).abs(STA_ABS, 0xA000); // LDA $12
    a.label("no_chr").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::RENDER_BLIP]).branch(BEQ, "done");
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2001).op(&[0xEA; 6]);
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x2001);
    a.label("done").op(&[0x68, 0x40]);
    let (code, labels) = a.finish();

    let mut prg = prg(8, &[]);
    let last = 7 * 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    // Sprites at $FE00: tiles of both parities (8x16 sprites mix the pattern tables).
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8 | if i & 4 != 0 { 0x40 } else { 0 }, (i * 13) as u8];
        prg[last + 0x1E00 + i * 4..][..4].copy_from_slice(&s);
    }
    prg[last + 0x1FF0..][..4].copy_from_slice(&[ctrl, mask, !latch, flags]);
    let vectors = [labels["nmi"], labels["reset"], labels["irq"]];
    for (i, v) in vectors.iter().enumerate() {
        prg[last + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    (cart48(&prg, &chr(32)), labels["irq"])
}

fn board(nes: &Nes) -> &okfc_core::mapper::Tc0190 {
    match &nes.bus.mapper {
        Mapper::Tc0190(m) => m,
        _ => unreachable!(),
    }
}

/// Why a loop stepping until the TC0690 has raised the IRQ of line 19 of frame 3 can get to
/// the next frame first.
const NOT_RAISED: &str = "no IRQ raised in frame 3, or raised and asserted within one step: a step runs a whole \
    instruction or interrupt sequence, which can take longer than the 12 dots between the two";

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
fn irq_comes_12_dots_after_an_mmc3s() {
    // Background from $0000, sprites from $1000: the counter is clocked at dot 261 of every
    // rendered line, the pre-render line included. Reloaded with N in vblank, an MMC3 raises
    // the IRQ at the end of dot 261 of line N-1, and the CPU enters the handler 7+ cycles
    // later; the TC0690's IRQ asserts 12 dots later.
    let (cart, irq) = irq_program(0x08, 0x1E, 20, 0);
    let mut nes = Nes::new(&cart).unwrap();
    let (line, dot) = first_irq_after(&mut nes, irq, 3);
    assert_eq!(line, 19);
    let asserted = 261 + 12;
    assert!((asserted + 21..asserted + 21 + 3 * 8).contains(&dot), "dot {dot}");

    // The board's own account, with the PPU caught up at every dot: raised at the rise, then
    // asserted once the PPU has finished the 12th dot after it.
    let mut nes = Nes::new(&cart).unwrap();
    nes.bus.set_ppu_lockstep(true);
    while nes.frame_count() < 3 {
        nes.step();
    }
    while board(&nes).irq().due.is_none() {
        assert!(nes.frame_count() < 4, "{NOT_RAISED}");
        assert!(!nes.bus.mapper.irq_line());
        nes.step();
    }
    let due = board(&nes).irq().due.unwrap();
    let ppu = &nes.bus.ppu;
    assert_eq!(ppu.scanline, 19);
    assert_eq!(due, ppu.dot_clock() - u64::from(ppu.dot) + 262 + IRQ_DELAY_DOTS, "dot {}", ppu.dot);
    while !nes.bus.mapper.irq_line() {
        assert!(nes.bus.ppu.dot_clock() < due, "late");
        nes.step();
    }
    assert!(nes.bus.ppu.dot_clock() >= due && board(&nes).irq().due.is_none());

    // Latch 0 (written as $FF): an IRQ on every line.
    let (cart, _) = irq_program(0x08, 0x1E, 0, 0);
    let mut nes = Nes::new(&cart).unwrap();
    while nes.frame_count() < 4 {
        nes.step();
    }
    let before = nes.bus.peek(0x12);
    nes.run_frame();
    assert_eq!(nes.bus.peek(0x12).wrapping_sub(before), 241);
}

#[test]
fn c003_cancels_a_raised_irq_and_save_states_keep_one() {
    let (cart, _) = irq_program(0x08, 0x1E, 20, 0);
    // Caught up at every dot, this console is the reference for the one restored below,
    // which forecasts the IRQ.
    let mut nes = Nes::new(&cart).unwrap();
    nes.bus.set_ppu_lockstep(true);
    while nes.frame_count() < 3 {
        nes.step();
    }
    while board(&nes).irq().due.is_none() {
        assert!(nes.frame_count() < 4, "{NOT_RAISED}");
        nes.step();
    }
    // A save state taken between the rise and the IRQ, run on in another console that
    // forecasts the IRQ.
    let state = nes.save_state();
    let mut other = Nes::new(&cart).unwrap();
    other.load_state(&state).unwrap();
    for frame in 0..3 {
        nes.run_frame();
        other.run_frame();
        // Not the whole states: their scheduled PPU events differ.
        assert!(observable(&nes) == observable(&other), "frame {frame}: the restored console runs alike");
    }

    // Acknowledged before it asserts, the IRQ does not come.
    let mut nes = Nes::new(&cart).unwrap();
    nes.load_state(&state).unwrap();
    nes.bus.write_access(0xC003, 0);
    assert_eq!(board(&nes).irq().due, None);
    let count = nes.bus.peek(0x12);
    for _ in 0..30 {
        nes.step();
    }
    nes.bus.sync_ppu();
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(nes.bus.peek(0x12), count);
}

/// Everything the program can observe, plus the picture.
fn observable(nes: &Nes) -> (Vec<u8>, Vec<u8>, Vec<u16>, String, u64) {
    let c = &nes.cpu;
    let regs = vec![c.a, c.x, c.y, c.s, c.p, c.pc as u8, (c.pc >> 8) as u8];
    let ram = nes.bus.arena.region_dump(Region::Ram);
    (regs, ram, nes.frame_buffer().to_vec(), format!("{:?}", nes.bus.mapper.snapshot()), nes.cycles())
}

/// Run `cart` with the PPU forecasting mapper IRQs and with the PPU caught up at every dot;
/// both must behave identically.
fn compare_with_lockstep(cart: &Cartridge, region: Option<ConsoleRegion>, frames: u64, what: &str) {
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
}

#[test]
fn irq_forecasts_match_a_lockstep_ppu() {
    use flag::*;
    let variants: &[(&str, u8, u8, u8, u8)] = &[
        ("bg $0000, sprites $1000", 0x08, 0x1E, 20, CHR | PALETTE),
        ("bg $1000, sprites $0000", 0x10, 0x1E, 20, CHR | PALETTE),
        ("8x16 sprites, bg $0000", 0x20, 0x1E, 10, CHR | PALETTE),
        ("8x16 sprites, bg $1000", 0x30, 0x1E, 7, CHR),
        ("IRQ every line", 0x08, 0x1E, 0, CHR),
        ("rendering blips", 0x08, 0x1E, 30, RENDER_BLIP | CHR | PALETTE),
        ("8x16 with rendering blips", 0x20, 0x1E, 3, RENDER_BLIP | CHR),
        ("both tables at $1000", 0x18, 0x1E, 5, CHR),
        ("clocked by palette writes only", 0x00, 0x1E, 3, PALETTE | PRG),
        ("background only", 0x08, 0x0A, 50, CHR | PRG),
    ];
    let mut irqs = 0;
    for &(what, ctrl, mask, latch, flags) in variants {
        let (cart, _) = irq_program(ctrl, mask, latch, flags);
        compare_with_lockstep(&cart, None, 12, what);
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..12 {
            nes.run_frame();
        }
        irqs += u32::from(nes.bus.peek(0x12));
    }
    assert!(irqs > 1000, "the programs should take IRQs ({irqs})");
    let (cart, _) = irq_program(0x08, 0x1E, 20, flag::CHR | flag::PALETTE);
    compare_with_lockstep(&cart, Some(ConsoleRegion::Pal), 12, "PAL");
}

#[test]
fn snapshots_tell_the_chips_apart() {
    let mut m33 = Mapper::new(&cart(&prg(8, &[]), &chr(32))).unwrap();
    let mut m48 = Mapper::new(&cart48(&prg(8, &[]), &chr(32))).unwrap();
    let (s33, s48) = (m33.snapshot(), m48.snapshot());
    // Mapper 33 states hold no IRQ state.
    assert!(matches!(s33, okfc_core::mapper::MapperSnapshot::Tc0190 { .. }), "{s33:?}");
    assert!(m33.restore(&s48).is_err() && m48.restore(&s33).is_err());
    assert!(m33.restore(&s33).is_ok() && m48.restore(&s48).is_ok());
}
