//! Mapper 33 (Taito TC0190): PRG and CHR bank switching, the fixed banks, the register
//! mirrors, the mirroring bit, header checks, CHR-RAM, save states, and mid-frame switches of
//! the CHR banks and the mirroring rendered in batches like dot by dot, using synthetic
//! cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::{Mapper, Nametable};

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
    let nes = render_like_dot_by_dot(&cart(&render_program(0x8000), &chr(32)), "mapper 33");
    for b in 0..4 {
        assert!(nes.bus.peek(0x0300 + b) != 0, "the loop ran in bank {b}");
    }
    // Lines in page 0 only (horizontal) and lines showing page 1 (vertical).
    let lines: Vec<(bool, bool)> = nes
        .frame_buffer()
        .chunks(256)
        .map(|line| (line.iter().any(|&p| p as u8 & 0x3F == RED), line.iter().any(|&p| p as u8 & 0x3F == GREEN)))
        .collect();
    assert!(lines.iter().any(|&(red, green)| red && !green), "no page 0 line");
    assert!(lines.iter().filter(|&&(_, green)| green).count() > 50, "few page 1 lines");
}
