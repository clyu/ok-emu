//! Mapper 66 (GxROM): PRG and CHR bank switching under running code, the latch bits of
//! standard, MHROM and oversize images, bus conflicts, header checks, CHR-RAM, save states,
//! and mid-frame bank switches rendered in batches like dot by dot, using synthetic
//! cartridges. Mapper 140 (Jaleco JF-11/JF-14): the same with its latch at $6000-$7FFF, its
//! four CHR bits, and no PRG-RAM whatever the header says. Mapper 86 (Jaleco JF-13): the same
//! with its register at $6000-$6FFF, the high CHR bit in bit 6, and the writes to its speech
//! chip at $7000-$7FFF doing nothing.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::Mapper;

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// NES 2.0 image of mapper `mapper` (66, 140 or 86) with vertical mirroring. Without `chr`, the
/// board has 32 KiB of CHR-RAM.
fn image_of(mapper: u8, prg: &[u8], chr: &[u8]) -> Vec<u8> {
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let chr_ram = if chr.is_empty() { 0x09 } else { 0 };
    let (flags6, flags7) = (mapper << 4 | 0x01, mapper & 0xF0 | 0x08);
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, flags6, flags7, 0, 0, 0, chr_ram, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

/// NES 2.0 GxROM image ([`image_of`]).
fn image(prg: &[u8], chr: &[u8]) -> Vec<u8> {
    image_of(66, prg, chr)
}

fn cart_of(mapper: u8, prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image_of(mapper, prg, chr)).unwrap()
}

fn cart(prg: &[u8], chr: &[u8]) -> Cartridge {
    cart_of(66, prg, chr)
}

/// `banks` 32 KiB banks, each starting with its number followed by a routine `INC $0310+bank;
/// RTS` at $8001. Every bank holds the same `code` at $E000 (a PRG switch replaces the code
/// doing it), a table at $FF00 with `table[n] = n` (latch writes free of bus conflicts), and
/// vectors: reset to $E000, NMI and IRQ to an RTI placed after `code`.
fn prg(banks: usize, code: &[u8]) -> Vec<u8> {
    let rti = 0xE000 + code.len() as u16;
    let mut prg = vec![0xEA; banks * 0x8000];
    for (b, bank) in prg.chunks_mut(0x8000).enumerate() {
        bank[..5].copy_from_slice(&[b as u8, 0xEE, 0x10 + b as u8, 0x03, 0x60]);
        bank[0x6000..][..code.len()].copy_from_slice(code);
        bank[usize::from(rti) - 0x8000] = 0x40;
        for n in 0..0xFAu8 {
            bank[0x7F00 + usize::from(n)] = n;
        }
        let [lo, hi] = rti.to_le_bytes();
        bank[0x7FFA..].copy_from_slice(&[lo, hi, 0x00, 0xE0, lo, hi]);
    }
    prg
}

/// `banks` 8 KiB CHR-ROM banks, each holding its number at $0000, `$80 | bank` at $1FFF and a
/// pattern of its own elsewhere.
fn chr(banks: usize) -> Vec<u8> {
    (0..banks * 0x2000)
        .map(|i| {
            let bank = (i / 0x2000) as u8;
            match i % 0x2000 {
                0 => bank,
                0x1FFF => 0x80 | bank,
                _ => (i as u32).wrapping_mul(37) as u8 ^ bank.wrapping_mul(11),
            }
        })
        .collect()
}

/// Code assembled at $E000.
struct Asm(Vec<u8>);

impl Asm {
    fn here(&self) -> u16 {
        0xE000 + self.0.len() as u16
    }

    fn branch(&mut self, op: u8, target: u16) {
        let next = self.here() + 2;
        self.0.extend([op, target.wrapping_sub(next) as u8]);
    }

    /// SEI CLD, stack, rendering off, and two waits for vblank (the PPU ignores writes until it
    /// has warmed up).
    fn init(&mut self) {
        self.0.extend([0x78, 0xD8, 0xA2, 0xFF, 0x9A]);
        self.0.extend([0xA9, 0x00, 0x8D, 0x00, 0x20, 0x8D, 0x01, 0x20]);
        for _ in 0..2 {
            let vbl = self.here();
            self.0.extend([0x2C, 0x02, 0x20]); // BIT $2002
            self.branch(BPL, vbl);
        }
    }
}

/// A program at $E000 that selects PRG and CHR bank X together for each X below `banks`,
/// writing the latch at `latch` + X * $11 (the value read from the table), storing the bank
/// marker of $8000 at $0300+X, calling the bank's routine (which counts at $0310+bank) and
/// storing CHR $0000, read through $2007, at $0320+X. It ends looping at the address it
/// returns.
fn walk(banks: usize, latch: u16) -> (Vec<u8>, u16) {
    let [latch_lo, latch_hi] = latch.to_le_bytes();
    let mut a = Asm(Vec::new());
    a.init();
    a.0.extend([0xA2, 0x00]); // LDX #$00
    let step = a.here();
    a.0.extend([0x8A, 0x0A, 0x0A, 0x0A, 0x0A]); // TXA ASL ASL ASL ASL
    a.0.extend([0x86, 0x00, 0x05, 0x00, 0xA8]); // STX $00 ORA $00 TAY: latch X * $11
    a.0.extend([0xB9, 0x00, 0xFF, 0x99, latch_lo, latch_hi]); // LDA $FF00,Y STA latch,Y
    a.0.extend([0xAD, 0x00, 0x80, 0x9D, 0x00, 0x03]); // LDA $8000 STA $0300,X
    a.0.extend([0x20, 0x01, 0x80]); // JSR $8001
    a.0.extend([0xA9, 0x00, 0x8D, 0x06, 0x20, 0x8D, 0x06, 0x20]); // PPU address $0000
    a.0.extend([0xAD, 0x07, 0x20, 0xAD, 0x07, 0x20, 0x9D, 0x20, 0x03]); // LDA $2007 x2 STA $0320,X
    a.0.extend([0xE8, 0xE0, banks as u8]); // INX CPX #banks
    a.branch(BNE, step);
    let end = a.here();
    let [lo, hi] = end.to_le_bytes();
    a.0.extend([0x4C, lo, hi]);
    (prg(banks, &a.0), end)
}

/// Write the latch as a program would, at the table entry that holds the same value.
fn select(nes: &mut Nes, value: u8) {
    nes.bus.write_access(0xFF00 + u16::from(value), value);
}

/// The PRG bank marker at $8000.
fn prg_bank(nes: &Nes) -> u8 {
    nes.bus.peek(0x8000)
}

/// The CHR bank marker at PPU $0000 (checked against $1FFF).
fn chr_bank(nes: &Nes) -> u8 {
    let bank = nes.bus.mapper.ppu_peek(0x0000);
    assert_eq!(nes.bus.mapper.ppu_peek(0x1FFF), 0x80 | bank, "whole 8 KiB window switched");
    bank
}

/// Runs [`walk`] on four banks of PRG-ROM and CHR-ROM of mapper `mapper`, called `name`, whose
/// program writes the latch at `latch`, and checks what it found in each bank.
fn walk_banks(mapper: u8, name: &str, latch: u16) {
    const BANKS: usize = 4;
    let (prg, end) = walk(BANKS, latch);
    let mut nes = Nes::new(&cart_of(mapper, &prg, &chr(BANKS))).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (u16::from(mapper), name));
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (0, 0), "power-on banks");
    for _ in 0..100_000 {
        if nes.cpu.pc == end {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, end, "program did not finish");
    for b in 0..BANKS as u16 {
        assert_eq!(nes.bus.peek(0x0300 + b), b as u8, "PRG bank marker {b}");
        assert_eq!(nes.bus.peek(0x0310 + b), 1, "routine in PRG bank {b}");
        assert_eq!(nes.bus.peek(0x0320 + b), b as u8, "CHR bank {b}");
    }
}

#[test]
fn program_switches_banks_and_reads_them() {
    walk_banks(66, "GxROM", 0xFF00);
}

#[test]
fn latch_selects_prg_and_chr_banks() {
    let (code, _) = walk(4, 0xFF00);
    let mut nes = Nes::new(&cart(&code, &chr(4))).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical, "the header's mirroring");
    select(&mut nes, 0x21);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (2, 1));
    // Bits 2-3 and 6-7 wrap at the bank counts of a standard image.
    select(&mut nes, 0xD6);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 2));
    // Writes below $8000 do nothing.
    nes.bus.write_access(0x6000, 0x33);
    nes.bus.write_access(0x5000, 0x33);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 2));

    // MHROM: 64 KiB of PRG-ROM and 16 KiB of CHR-ROM, so bits 5 and 1 do nothing.
    let mut mhrom = Nes::new(&cart(&prg(2, &[]), &chr(2))).unwrap();
    select(&mut mhrom, 0x33);
    assert_eq!((prg_bank(&mhrom), chr_bank(&mhrom)), (1, 1));
    select(&mut mhrom, 0x22);
    assert_eq!((prg_bank(&mhrom), chr_bank(&mhrom)), (0, 0));

    // Oversize: 512 KiB of PRG-ROM and 128 KiB of CHR-ROM use all eight bits.
    let mut big = Nes::new(&cart(&prg(16, &[]), &chr(16))).unwrap();
    select(&mut big, 0xB7);
    assert_eq!((prg_bank(&big), chr_bank(&big)), (11, 7));
    select(&mut big, 0x4C);
    assert_eq!((prg_bank(&big), chr_bank(&big)), (4, 12));

    // Horizontal mirroring from the header.
    let mut img = image(&prg(1, &[]), &chr(1));
    img[6] &= !1;
    let nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
}

#[test]
fn bus_conflicts_and_the_latch() {
    let mut nes = Nes::new(&cart(&prg(4, &[]), &chr(4))).unwrap();
    // $FF12 holds $12: writing $33 there latches $33 & $12.
    nes.bus.write_access(0xFF12, 0x33);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 2));
    // The ROM byte of the bank being switched away from counts.
    nes.bus.write_access(0xFF31, 0xFF);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (3, 1));
    nes.bus.write_access(0x8000, 0xFF);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (0, 3), "PRG bank 3 starts with its number");
}

#[test]
fn a_16_kib_image_is_mirrored() {
    let mut prg = vec![0xEA; 0x4000];
    prg[0] = 0x5A;
    prg[0x3FFC..].copy_from_slice(&[0x00, 0xC0, 0x00, 0xC0]);
    prg[0x3F00..0x3F10].copy_from_slice(&std::array::from_fn::<u8, 16, _>(|i| 0x10 | i as u8));
    let mut nes = Nes::new(&cart(&prg, &chr(4))).unwrap();
    assert_eq!((nes.bus.peek(0x8000), nes.bus.peek(0xC000)), (0x5A, 0x5A));
    nes.bus.write_access(0xFF02, 0x12);
    assert_eq!((nes.bus.peek(0x8000), nes.bus.peek(0xC000)), (0x5A, 0x5A));
    assert_eq!(chr_bank(&nes), 2);
}

#[test]
fn unsupported_headers_are_rejected() {
    // PRG-ROM: powers of two from 16 to 512 KiB.
    for units in [1usize, 2, 4, 8, 16, 32] {
        assert!(Mapper::new(&cart(&vec![0; units * 0x4000], &chr(4))).is_ok(), "{} KiB", units * 16);
    }
    for units in [3usize, 6, 12, 64] {
        let err = Mapper::new(&cart(&vec![0; units * 0x4000], &chr(4))).unwrap_err();
        assert!(err.to_string().contains("GxROM PRG-ROM"), "{} KiB: {err}", units * 16);
    }
    // CHR: up to 128 KiB.
    let err = Mapper::new(&cart(&prg(4, &[]), &chr(32))).unwrap_err();
    assert!(err.to_string().contains("GxROM CHR"), "256 KiB: {err}");
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = Nes::new(&cart(&prg(4, &[]), &[])).unwrap();
    assert_eq!(nes.bus.mapper.chr_len(), 0x8000);
    for bank in 0..4u8 {
        select(&mut nes, bank);
        nes.bus.mapper.ppu_write(0x0010, 0x40 | bank);
    }
    for bank in 0..4u8 {
        assert_eq!(nes.bus.mapper.chr_peek(usize::from(bank) * 0x2000 + 0x10), 0x40 | bank);
    }
    let state = nes.save_state();
    nes.bus.mapper.ppu_write(0x0010, 0xEE);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.ppu_peek(0x0010), 0x43, "CHR-RAM and bank restored");
}

#[test]
fn save_state_restores_both_banks() {
    let mut nes = Nes::new(&cart(&prg(4, &[]), &chr(4))).unwrap();
    select(&mut nes, 0x31);
    let state = nes.save_state();
    select(&mut nes, 0x12);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 2));
    nes.load_state(&state).unwrap();
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (3, 1));
    assert_eq!(nes.bus.read_access(0x8001), 0xEE, "PRG mapping restored");
    nes.power_on();
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (0, 0));
}

// ---------------------------------------------------------------------- rendering

/// A program that fills the nametable with tiles 0-255, turns the background and sprites on,
/// and then switches the latch at `latch` + Y in a loop, so that CHR switches land anywhere in
/// the lines and PRG switches replace the loop's code (the same in every bank) under it. The
/// loop calls each bank's routine, which counts at $0310+bank.
fn render_program(latch: u16) -> Vec<u8> {
    let [latch_lo, latch_hi] = latch.to_le_bytes();
    let mut a = Asm(Vec::new());
    a.init();
    a.0.extend([0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]); // $2006 = $3F00
    for color in [0x0F, 0x16, 0x2A, 0x12, 0x0F, 0x27, 0x19, 0x30] {
        a.0.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    a.0.extend([0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]); // $2006 = $2000
    a.0.extend([0xA0, 0x04, 0xA2, 0x00]); // LDY #4 LDX #0
    let fill = a.here();
    a.0.extend([0x8A, 0x8D, 0x07, 0x20, 0xE8]); // TXA STA $2007 INX
    a.branch(BNE, fill);
    a.0.push(0x88); // DEY
    a.branch(BNE, fill);
    a.0.extend([0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20]); // scroll 0, 0
    a.0.extend([0xA9, 0x1E, 0x8D, 0x01, 0x20]); // background and sprites on
    let main = a.here();
    a.0.extend([0xE8, 0x8A, 0x29, 0x33, 0xA8]); // INX TXA AND #$33 TAY
    a.0.extend([0xB9, 0x00, 0xFF, 0x99, latch_lo, latch_hi]); // LDA $FF00,Y STA latch,Y
    a.0.extend([0x20, 0x01, 0x80]); // JSR $8001
    let [lo, hi] = main.to_le_bytes();
    a.0.extend([0x4C, lo, hi]);
    prg(4, &a.0)
}

/// Runs [`render_program`] on `cart` in batches, dot by dot and caught up at every dot, and
/// compares the pictures.
fn render_like_dot_by_dot(cart: &Cartridge) {
    let mut fast = Nes::new(cart).unwrap();
    let mut dots = Nes::new(cart).unwrap();
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switches the CHR bank without catching the PPU up
    // first would show here.
    let mut lockstep = Nes::new(cart).unwrap();
    lockstep.bus.set_ppu_lockstep(true);
    for frame in 0..8 {
        fast.run_frame();
        dots.run_frame();
        lockstep.run_frame();
        assert!(fast.frame_buffer() == dots.frame_buffer(), "frame {frame}: pixels differ (dots)");
        assert!(fast.frame_buffer() == lockstep.frame_buffer(), "frame {frame}: pixels differ (lockstep)");
        assert!(fast.save_state() == dots.save_state(), "frame {frame}: state differs");
    }
    for b in 0..4 {
        assert!(fast.bus.peek(0x0310 + b) != 0, "the loop ran in bank {b}");
    }
}

#[test]
fn mid_frame_bank_switches_render_like_dot_by_dot() {
    render_like_dot_by_dot(&cart(&render_program(0xFF00), &chr(4)));
}

// ---------------------------------------------------------------------- mapper 140

#[test]
fn mapper_140_program_switches_banks_and_reads_them() {
    walk_banks(140, "Jaleco JF-11/JF-14", 0x6000);
}

#[test]
fn mapper_140_latch_is_at_6000_7fff() {
    // 128 KiB of PRG-ROM and of CHR-ROM: two PRG bits and four CHR bits.
    let mut nes = Nes::new(&cart_of(140, &prg(4, &[]), &chr(16))).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical, "the header's mirroring");
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (0, 0), "power-on banks");
    nes.bus.write_access(0x6000, 0x2B);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (2, 11));
    // Anywhere in the range; bits 6-7 do nothing.
    nes.bus.write_access(0x7FFF, 0xDE);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 14));
    // Writes to the ROM (where GxROM would latch 0) and below $6000 do nothing.
    nes.bus.write_access(0xFF00, 0x00);
    nes.bus.write_access(0x8000, 0x00);
    nes.bus.write_access(0x5FFF, 0x00);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 14));

    let state = nes.save_state();
    nes.bus.write_access(0x6000, 0x00);
    nes.load_state(&state).unwrap();
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 14), "save state");

    // Smaller CHR ignores the high bits.
    let mut small = Nes::new(&cart_of(140, &prg(4, &[]), &chr(4))).unwrap();
    small.bus.write_access(0x6123, 0x1E);
    assert_eq!((prg_bank(&small), chr_bank(&small)), (1, 2));
}

/// Mapper `mapper` (140 or 86) has no PRG-RAM, whatever the header says: its latch is written
/// at $6000, and reads of $6000-$7FFF are open bus.
fn has_no_prg_ram_whatever_the_header_says(mapper: u8) {
    // An iNES 1.0 header with the battery bit: such headers give 8 KiB of PRG-RAM, which would
    // take the latch's writes; and a NES 2.0 header with 8 KiB of PRG-RAM.
    let mut ines = image_of(mapper, &prg(4, &[]), &chr(4));
    ines[6] |= 0x02;
    ines[7] &= 0xF0;
    let mut nes2 = image_of(mapper, &prg(4, &[]), &chr(4));
    nes2[10] = 0x07;
    for img in [ines, nes2] {
        let cart = Cartridge::from_bytes(&img).unwrap();
        assert_eq!(cart.header.total_prg_ram(), 0x2000);
        let mut nes = Nes::new(&cart).unwrap();
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
        assert!(nes.battery_ram().is_empty(), "nothing for the battery to keep");
        nes.bus.write_access(0x6000, 0x12);
        assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 2), "the write reached the latch");
        // Reads are open bus.
        for addr in [0x6000, 0x7FFF] {
            nes.bus.open_bus = 0x60;
            assert_eq!(nes.bus.read_access(addr), 0x60, "${addr:04X}");
        }
    }
}

#[test]
fn mapper_140_has_no_prg_ram_whatever_the_header_says() {
    has_no_prg_ram_whatever_the_header_says(140);
}

#[test]
fn mapper_140_rejects_more_than_128_kib() {
    for units in [1usize, 2, 4, 8] {
        assert!(Mapper::new(&cart_of(140, &vec![0; units * 0x4000], &chr(4))).is_ok(), "{} KiB", units * 16);
    }
    for units in [6usize, 16, 32] {
        let err = Mapper::new(&cart_of(140, &vec![0; units * 0x4000], &chr(4))).unwrap_err();
        assert!(err.to_string().contains("mapper 140 PRG-ROM"), "{} KiB: {err}", units * 16);
    }
    let err = Mapper::new(&cart_of(140, &prg(4, &[]), &chr(32))).unwrap_err();
    assert!(err.to_string().contains("mapper 140 CHR"), "256 KiB: {err}");
}

#[test]
fn mapper_140_mid_frame_bank_switches_render_like_dot_by_dot() {
    render_like_dot_by_dot(&cart_of(140, &render_program(0x7F00), &chr(4)));
}

// ---------------------------------------------------------------------- mapper 86

#[test]
fn mapper_86_program_switches_banks_and_reads_them() {
    walk_banks(86, "Jaleco JF-13", 0x6000);
}

#[test]
fn mapper_86_register_is_at_6000_6fff() {
    // 128 KiB of PRG-ROM and 64 KiB of CHR-ROM: two PRG bits and three CHR bits.
    let mut nes = Nes::new(&cart_of(86, &prg(4, &[]), &chr(8))).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical, "the header's mirroring");
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (0, 0), "power-on banks");
    nes.bus.write_access(0x6000, 0x21);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (2, 1));
    // Bit 6 is the high CHR bit; anywhere in the range.
    nes.bus.write_access(0x6FFF, 0x43);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (0, 7));
    nes.bus.write_access(0x6800, 0x70);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (3, 4));
    // Bits 7 and 2-3 do nothing.
    nes.bus.write_access(0x6000, 0x9E);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 2));
    // The speech chip's register, the ROM and the area below $6000 do nothing to the banks.
    for addr in [0x7000, 0x7FFF, 0xFF00, 0xE000, 0x8000, 0x5FFF] {
        nes.bus.write_access(addr, 0x00);
        nes.bus.write_access(addr, 0x7F);
        assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 2), "${addr:04X}");
    }

    let state = nes.save_state();
    nes.bus.write_access(0x6000, 0x00);
    nes.load_state(&state).unwrap();
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 2), "save state");

    // Smaller CHR ignores the high bit.
    let mut small = Nes::new(&cart_of(86, &prg(4, &[]), &chr(4))).unwrap();
    small.bus.write_access(0x6123, 0x53);
    assert_eq!((prg_bank(&small), chr_bank(&small)), (1, 3));
}

#[test]
fn mapper_86_has_no_prg_ram_whatever_the_header_says() {
    has_no_prg_ram_whatever_the_header_says(86);
}

#[test]
fn mapper_86_rejects_more_than_128_kib_of_prg_or_64_kib_of_chr() {
    for units in [1usize, 2, 4, 8] {
        assert!(Mapper::new(&cart_of(86, &vec![0; units * 0x4000], &chr(8))).is_ok(), "{} KiB", units * 16);
    }
    for units in [6usize, 16, 32] {
        let err = Mapper::new(&cart_of(86, &vec![0; units * 0x4000], &chr(4))).unwrap_err();
        assert!(err.to_string().contains("mapper 86 PRG-ROM"), "{} KiB: {err}", units * 16);
    }
    let err = Mapper::new(&cart_of(86, &prg(4, &[]), &chr(16))).unwrap_err();
    assert!(err.to_string().contains("mapper 86 CHR"), "128 KiB: {err}");
}

#[test]
fn mapper_86_mid_frame_bank_switches_render_like_dot_by_dot() {
    render_like_dot_by_dot(&cart_of(86, &render_program(0x6F00), &chr(4)));
}
