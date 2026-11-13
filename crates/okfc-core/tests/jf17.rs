//! Mapper 72 (Jaleco JF-17): PRG and CHR banks loaded when their strobe bit rises, the fixed
//! bank at $C000, the header's mirroring, bus conflicts, header checks, save states, and
//! mid-frame switches of the CHR bank rendered in batches like dot by dot, using synthetic
//! cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::{Mapper, Nametable};

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// NES 2.0 mapper 72 image with `flags6` holding the header's mirroring bits. Without `chr`,
/// the board has 32 KiB of CHR-RAM.
fn image_with(prg: &[u8], chr: &[u8], flags6: u8) -> Vec<u8> {
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let chr_ram = if chr.is_empty() { 0x09 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, 0x80 | flags6, 0x48, 0, 0, 0, chr_ram];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

/// A board with vertical mirroring.
fn cart(prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image_with(prg, chr, 0x01)).unwrap()
}

/// `banks` 16 KiB banks, each starting with its number followed by a routine `INC $0310+bank;
/// RTS` at $8001. The last bank, fixed at $C000, holds `code` at $E000, a table at $FE00 with
/// `table[n] = n` (latch writes free of bus conflicts), and vectors: reset to $E000, NMI and
/// IRQ to an RTI placed after `code`.
fn prg(banks: usize, code: &[u8]) -> Vec<u8> {
    let rti = 0xE000 + code.len() as u16;
    let mut prg = vec![0xEA; banks * 0x4000];
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        bank[..5].copy_from_slice(&[b as u8, 0xEE, 0x10 + b as u8, 0x03, 0x60]);
    }
    let fixed = &mut prg[(banks - 1) * 0x4000..];
    fixed[0x2000..][..code.len()].copy_from_slice(code);
    fixed[usize::from(rti) - 0xC000] = 0x40;
    for n in 0..=0xFFu8 {
        fixed[0x3E00 + usize::from(n)] = n;
    }
    let [lo, hi] = rti.to_le_bytes();
    fixed[0x3FFA..].copy_from_slice(&[lo, hi, 0x00, 0xE0, lo, hi]);
    prg
}

/// `banks` 8 KiB CHR-ROM banks, each holding its number at $0000, `$80 | bank` at $1FFF, tile
/// $00 of the pattern table at $1000 solid in color 1 in odd banks and in color 0 in even ones,
/// and a pattern of its own elsewhere.
fn chr(banks: usize) -> Vec<u8> {
    (0..banks * 0x2000)
        .map(|i| {
            let bank = (i / 0x2000) as u8;
            match i % 0x2000 {
                0 => bank,
                0x1FFF => 0x80 | bank,
                0x1000..0x1008 => 0xFF * (bank & 1),
                0x1008..0x1010 => 0,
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

    /// Write the latch through the table at $FE00: `LDA #value; STA $FE00+value`.
    fn select(&mut self, value: u8) {
        self.0.extend([0xA9, value, 0x8D, value, 0xFE]);
    }
}

/// A program at $E000 that, for each X below `banks`, loads PRG bank X & 7 and CHR bank X as
/// the games do (the bank with the strobe set, then with it clear), stores the bank marker of
/// $8000 at $0300+X and the one of $C000 at $0330+X, calls the bank's routine (which counts at
/// $0310+bank) and stores CHR $0000, read through $2007, at $0320+X. It ends looping at the
/// address it returns.
fn walk(banks: usize) -> (Vec<u8>, u16) {
    let mut a = Asm(Vec::new());
    a.init();
    a.0.extend([0xA2, 0x00]); // LDX #$00
    let step = a.here();
    for strobe in [0x80, 0x40] {
        a.0.extend([0x8A, 0x09, strobe, 0xA8]); // TXA ORA #strobe TAY
        a.0.extend([0xB9, 0x00, 0xFE, 0x99, 0x00, 0xFE]); // LDA $FE00,Y STA $FE00,Y
        a.0.extend([0xBD, 0x00, 0xFE, 0x9D, 0x00, 0xFE]); // LDA $FE00,X STA $FE00,X
    }
    a.0.extend([0xAD, 0x00, 0x80, 0x9D, 0x00, 0x03]); // LDA $8000 STA $0300,X
    a.0.extend([0xAD, 0x00, 0xC0, 0x9D, 0x30, 0x03]); // LDA $C000 STA $0330,X
    a.0.extend([0x20, 0x01, 0x80]); // JSR $8001
    a.0.extend([0xA9, 0x00, 0x8D, 0x06, 0x20, 0x8D, 0x06, 0x20]); // PPU address $0000
    a.0.extend([0xAD, 0x07, 0x20, 0xAD, 0x07, 0x20, 0x9D, 0x20, 0x03]); // LDA $2007 x2 STA $0320,X
    a.0.extend([0xE8, 0xE0, banks as u8]); // INX CPX #banks
    a.branch(BNE, step);
    let end = a.here();
    let [lo, hi] = end.to_le_bytes();
    a.0.extend([0x4C, lo, hi]);
    (prg(8, &a.0), end)
}

/// Write the latch as a program would, at the table entry that holds the same value.
fn select(nes: &mut Nes, value: u8) {
    nes.bus.write_access(0xFE00 + u16::from(value), value);
}

/// The PRG bank markers at $8000 and $C000.
fn prg_banks(nes: &Nes) -> (u8, u8) {
    (nes.bus.peek(0x8000), nes.bus.peek(0xC000))
}

/// The CHR bank marker at PPU $0000 (checked against $1FFF).
fn chr_bank(nes: &Nes) -> u8 {
    let bank = nes.bus.mapper.ppu_peek(0x0000);
    assert_eq!(nes.bus.mapper.ppu_peek(0x1FFF), 0x80 | bank, "whole 8 KiB window switched");
    bank
}

/// The PRG and CHR banks and the 74161's nibble.
fn banks(nes: &Nes) -> ((u8, u8), u8, u8) {
    let Mapper::Jf17(m) = &nes.bus.mapper else { panic!("not a JF-17 board") };
    (prg_banks(nes), chr_bank(nes), m.state().latch)
}

/// The CIRAM pages of the four nametables.
fn nametables(m: &Mapper) -> [u8; 4] {
    std::array::from_fn(|t| match m.nametable(t as u16) {
        Nametable::Ciram(page) => page,
        Nametable::Board => panic!("nametable {t} on the board"),
    })
}

#[test]
fn program_switches_banks_and_reads_them() {
    let (prg, end) = walk(16);
    let mut nes = Nes::new(&cart(&prg, &chr(16))).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (72, "Jaleco JF-17"));
    assert_eq!(banks(&nes), ((0, 7), 0, 0), "power-on banks");
    for _ in 0..200_000 {
        if nes.cpu.pc == end {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, end, "program did not finish");
    for b in 0..16u16 {
        let prg = (b & 7) as u8;
        assert_eq!(nes.bus.peek(0x0300 + b), prg, "PRG bank marker {b}");
        assert_eq!(nes.bus.peek(0x0320 + b), b as u8, "CHR bank {b}");
        assert_eq!(nes.bus.peek(0x0330 + b), 7, "$C000 stays on the last bank");
    }
    // Each PRG bank's routine ran twice: bit 3 is no PRG bank line.
    for b in 0..8 {
        assert_eq!(nes.bus.peek(0x0310 + b), 2, "routine in PRG bank {b}");
    }
}

#[test]
fn a_bank_loads_when_its_strobe_rises() {
    let mut nes = Nes::new(&cart(&prg(8, &[]), &chr(16))).unwrap();
    // P rising loads the PRG bank from bits 0-2, C rising the CHR bank from bits 0-3; the
    // 74161 keeps the high nibble.
    select(&mut nes, 0x85);
    assert_eq!(banks(&nes), ((5, 7), 0, 0x80));
    select(&mut nes, 0x4B);
    assert_eq!(banks(&nes), ((5, 7), 11, 0x40), "P falls, C rises");
    // A strobe that stays set loads nothing.
    select(&mut nes, 0x42);
    assert_eq!(banks(&nes), ((5, 7), 11, 0x40));
    select(&mut nes, 0x03);
    assert_eq!(banks(&nes), ((5, 7), 11, 0x00), "both clear: nothing loads");
    select(&mut nes, 0x43);
    assert_eq!(banks(&nes), ((5, 7), 3, 0x40));
    // Both rising load the same nibble; bit 3 is no PRG bank line.
    select(&mut nes, 0x0E);
    select(&mut nes, 0xCE);
    assert_eq!(banks(&nes), ((6, 7), 14, 0xC0));
    select(&mut nes, 0xC1);
    assert_eq!(banks(&nes), ((6, 7), 14, 0xC0), "both still set");
    // The speech chip's bits go to the 74161 and load nothing.
    select(&mut nes, 0x31);
    assert_eq!(banks(&nes), ((6, 7), 14, 0x30));
    select(&mut nes, 0xB2);
    assert_eq!(banks(&nes), ((2, 7), 14, 0xB0));
    // Writes below $8000 reach neither chip: P stays set.
    nes.bus.write_access(0x6000, 0x00);
    nes.bus.write_access(0x5000, 0x00);
    select(&mut nes, 0x84);
    assert_eq!(banks(&nes), ((2, 7), 14, 0x80));
    // The mirroring stays the header's.
    assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), (Mirroring::Vertical, [0, 1, 0, 1]));
}

#[test]
fn bus_conflicts_reach_both_chips() {
    let mut nes = Nes::new(&cart(&prg(8, &[]), &chr(16))).unwrap();
    // $FE85 holds $85: writing $FF there latches $85.
    nes.bus.write_access(0xFE85, 0xFF);
    assert_eq!(banks(&nes), ((5, 7), 0, 0x80));
    // $FE45 holds $45: P falls through the conflict, C rises with bank 5.
    nes.bus.write_access(0xFE45, 0xFF);
    assert_eq!(banks(&nes), ((5, 7), 5, 0x40));
    // $FE07 holds $07: the strobes written are lost, so nothing loads, and they fall.
    nes.bus.write_access(0xFE07, 0xC7);
    assert_eq!(banks(&nes), ((5, 7), 5, 0x00));
    // $FEC6 holds $C6: the bank bits written are ANDed with it.
    nes.bus.write_access(0xFEC6, 0xC3);
    assert_eq!(banks(&nes), ((2, 7), 2, 0xC0));
}

#[test]
fn only_a_rising_c_reaches_the_ppu() {
    let mut nes = Nes::new(&cart(&prg(8, &[]), &chr(16))).unwrap();
    let reaches = |nes: &Nes, addr, value| nes.bus.mapper.write_reaches_ppu(addr, value);
    assert!(reaches(&nes, 0x8000, 0x40) && reaches(&nes, 0xFFFF, 0xFF));
    assert!(!reaches(&nes, 0x8000, 0xBF) && !reaches(&nes, 0x7FFF, 0x40));
    select(&mut nes, 0x41);
    assert!(!reaches(&nes, 0x8000, 0x42), "C already set");
    select(&mut nes, 0x81);
    assert!(reaches(&nes, 0x8000, 0x42));
}

#[test]
fn the_header_gives_the_mirroring() {
    let (p, c) = (prg(8, &[]), chr(16));
    for (flags6, mirroring, pages) in
        [(0x00, Mirroring::Horizontal, [0, 0, 1, 1]), (0x01, Mirroring::Vertical, [0, 1, 0, 1])]
    {
        let mut nes = Nes::new(&Cartridge::from_bytes(&image_with(&p, &c, flags6)).unwrap()).unwrap();
        assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), (mirroring, pages));
        for value in [0xFF, 0x00, 0xC0, 0x3F] {
            select(&mut nes, value);
            assert_eq!(nes.bus.mapper.mirroring(), mirroring, "flags 6 ${flags6:02X}, latch ${value:02X}");
        }
    }
    // An iNES 1.0 header.
    let mut img = vec![b'N', b'E', b'S', 0x1A, 8, 16, 0x81, 0x40, 0, 0, 0, 0, 0, 0, 0, 0];
    img.extend_from_slice(&p);
    img.extend_from_slice(&c);
    let m = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!((m.number(), m.name(), m.mirroring()), (72, "Jaleco JF-17", Mirroring::Vertical));
}

#[test]
fn smaller_images_keep_fewer_bank_bits() {
    // 32 KiB of PRG-ROM and 16 KiB of CHR-ROM keep one bank bit each.
    let mut nes = Nes::new(&cart(&prg(2, &[]), &chr(2))).unwrap();
    assert_eq!(prg_banks(&nes), (0, 1));
    select(&mut nes, 0xC7);
    assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((1, 1), 1));
    select(&mut nes, 0x06);
    select(&mut nes, 0xC6);
    assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((0, 1), 0));
    // 16 KiB shows at both windows.
    let mut nes = Nes::new(&cart(&prg(1, &[]), &chr(1))).unwrap();
    select(&mut nes, 0xC3);
    assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((0, 0), 0));
}

#[test]
fn unsupported_headers_are_rejected() {
    let image = |units: usize, chr: &[u8]| image_with(&vec![0; units * 0x4000], chr, 0x01);
    // PRG-ROM: powers of two from 16 to 128 KiB.
    for units in [1, 2, 4, 8] {
        assert!(Mapper::new(&Cartridge::from_bytes(&image(units, &chr(16))).unwrap()).is_ok(), "{units} banks");
    }
    for units in [3usize, 6, 16] {
        let err = Mapper::new(&Cartridge::from_bytes(&image(units, &chr(4))).unwrap()).unwrap_err();
        assert!(err.to_string().contains("PRG-ROM must be"), "{} KiB: {err}", units * 16);
    }
    // CHR: up to 128 KiB.
    let err = Mapper::new(&Cartridge::from_bytes(&image(8, &chr(32))).unwrap()).unwrap_err();
    assert!(err.to_string().contains("8 to 128 KiB of CHR"), "256 KiB: {err}");
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = Nes::new(&cart(&prg(4, &[]), &[])).unwrap();
    assert_eq!(nes.bus.mapper.chr_len(), 0x8000);
    for bank in 0..4u8 {
        select(&mut nes, bank);
        select(&mut nes, 0x40 | bank);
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
fn save_state_restores_the_banks_and_the_strobes() {
    let mut nes = Nes::new(&cart(&prg(8, &[]), &chr(16))).unwrap();
    select(&mut nes, 0x4A);
    select(&mut nes, 0xB3);
    let state = nes.save_state();
    select(&mut nes, 0x05);
    select(&mut nes, 0xC5);
    assert_eq!(banks(&nes), ((5, 7), 5, 0xC0));
    nes.load_state(&state).unwrap();
    assert_eq!(banks(&nes), ((3, 7), 10, 0xB0));
    assert_eq!(nes.bus.read_access(0x8001), 0xEE, "PRG mapping restored");
    // P is still set: setting it again loads nothing, while C rises.
    select(&mut nes, 0xC6);
    assert_eq!(banks(&nes), ((3, 7), 6, 0xC0));
    nes.power_on();
    assert_eq!(banks(&nes), ((0, 7), 0, 0));
    select(&mut nes, 0x84);
    assert_eq!(banks(&nes), ((4, 7), 0, 0x80), "P clear after power-on");
}

// ---------------------------------------------------------------------- rendering

const RED: u8 = 0x16;

/// A program that fills both nametables with tile $00 of the pattern table at $1000 in palette
/// 0, turns the background on, and then writes the latch in a loop of varying length, as the
/// games do: a value with strobes set, then the same with them clear. The CHR bank alternates
/// between even banks, whose tile $00 shows the backdrop, and odd ones, whose tile $00 is red,
/// so the switches show in the lines they land in; PRG switches change the routine it calls
/// (which counts at $0310+bank), and the speech chip's bits change along.
fn render_program() -> Vec<u8> {
    let mut a = Asm(Vec::new());
    a.init();
    // Palette 0: black backdrop, red.
    a.0.extend([0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]);
    a.0.extend([0xA9, 0x0F, 0x8D, 0x07, 0x20, 0xA9, RED, 0x8D, 0x07, 0x20]);
    // $2000-$27FF: tile $00, attributes 0.
    a.0.extend([0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]);
    a.0.extend([0xA2, 0x00, 0xA0, 0x08]); // LDX #0 LDY #8
    let fill = a.here();
    a.0.extend([0x8D, 0x07, 0x20, 0xE8]); // STA $2007 INX
    a.branch(BNE, fill);
    a.0.push(0x88); // DEY
    a.branch(BNE, fill);
    a.select(0x00);
    // Scroll 0, 0, background from $1000, background on.
    a.0.extend([0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20]);
    a.0.extend([0xA9, 0x10, 0x8D, 0x00, 0x20, 0xA9, 0x0A, 0x8D, 0x01, 0x20]);
    let main = a.here();
    // INX TXA AND #$1F TAY LDA $FD00,Y TAY: the next latch value from the sequence table.
    a.0.extend([0xE8, 0x8A, 0x29, 0x1F, 0xA8, 0xB9, 0x00, 0xFD, 0xA8]);
    a.0.extend([0xB9, 0x00, 0xFE, 0x99, 0x00, 0xFE]); // LDA $FE00,Y STA $FE00,Y
    a.0.extend([0x29, 0x3F, 0xA8]); // AND #$3F TAY: strobes clear
    a.0.extend([0xB9, 0x00, 0xFE, 0x99, 0x00, 0xFE]); // LDA $FE00,Y STA $FE00,Y
    a.0.extend([0x20, 0x01, 0x80]); // JSR $8001
    a.0.extend([0x8A, 0x29, 0x1F, 0xA8, 0xC8]); // TXA AND #$1F TAY INY: wait 1-32 rounds
    let delay = a.here();
    a.0.push(0x88); // DEY
    a.branch(BNE, delay);
    let [lo, hi] = main.to_le_bytes();
    a.0.extend([0x4C, lo, hi]);

    let mut prg = prg(4, &a.0);
    let fixed = &mut prg[3 * 0x4000..];
    // Latch values: CHR loads (C) on even steps, going round banks 0-3; PRG loads (P) on odd
    // ones, going round banks 0-3 more slowly; both every eighth step; the speech chip's
    // bits change every other step.
    for i in 0..32u8 {
        let strobes = match i % 8 {
            7 => 0xC0,
            n if n % 2 == 0 => 0x40,
            _ => 0x80,
        };
        let bank = if i % 2 == 0 { i / 2 % 4 } else { i / 4 % 4 };
        fixed[0x3D00 + usize::from(i)] = strobes | (i << 3 & 0x30) | bank;
    }
    prg
}

#[test]
fn mid_frame_switches_render_like_dot_by_dot() {
    let cart = cart(&render_program(), &chr(4));
    let mut fast = Nes::new(&cart).unwrap();
    let mut dots = Nes::new(&cart).unwrap();
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switches the CHR bank without catching the PPU up
    // first would show here.
    let mut lockstep = Nes::new(&cart).unwrap();
    lockstep.bus.set_ppu_lockstep(true);
    let (mut red, mut black) = (0, 0);
    for frame in 0..8 {
        fast.run_frame();
        dots.run_frame();
        lockstep.run_frame();
        // $2002 reads may leave the batched PPU behind (it catches up when that matters).
        fast.bus.sync_ppu();
        dots.bus.sync_ppu();
        assert!(fast.frame_buffer() == dots.frame_buffer(), "frame {frame}: pixels differ (dots)");
        assert!(fast.frame_buffer() == lockstep.frame_buffer(), "frame {frame}: pixels differ (lockstep)");
        assert!(fast.save_state() == dots.save_state(), "frame {frame}: state differs");
        for line in fast.frame_buffer().chunks(256) {
            red += usize::from(line.iter().any(|&p| p & 0x3F == u16::from(RED)));
            black += usize::from(line.iter().any(|&p| p & 0x3F == 0x0F));
        }
    }
    for b in 0..4 {
        assert!(fast.bus.peek(0x0310 + b) != 0, "the loop ran in bank {b}");
    }
    // Both kinds of CHR bank showed, in many lines each.
    assert!(red > 200 && black > 200, "lines with red: {red}, with black: {black}");
}
