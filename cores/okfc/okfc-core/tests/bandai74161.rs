//! Mappers 70 and 152 (Bandai 74161/32): PRG and CHR bank switching, the fixed bank at $C000,
//! mapper 70's fixed mirroring and mapper 152's one-screen page, which header selects which
//! board, bus conflicts, header checks, CHR-RAM, save states, and mid-frame switches of the
//! CHR bank and the page rendered in batches like dot by dot, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::{Mapper, Nametable};

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// NES 2.0 image of `mapper` with `flags6` holding the header's mirroring bits. Without `chr`,
/// the board has 32 KiB of CHR-RAM.
fn image_with(mapper: u8, prg: &[u8], chr: &[u8], flags6: u8) -> Vec<u8> {
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let chr_ram = if chr.is_empty() { 0x09 } else { 0 };
    let (lo, hi) = (mapper << 4, mapper & 0xF0);
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, lo | flags6, hi | 0x08, 0, 0, 0, chr_ram];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

/// A mapper 70 board with vertical mirroring, or a mapper 152 board.
fn cart(mapper: u8, prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image_with(mapper, prg, chr, if mapper == 70 { 0x01 } else { 0 })).unwrap()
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

    /// Write the latch through the table at $FE00: `LDA #value; STA $FE00+value`.
    fn select(&mut self, value: u8) {
        self.0.extend([0xA9, value, 0x8D, value, 0xFE]);
    }
}

/// A program at $E000 that selects PRG and CHR bank X together for each X below `banks`,
/// storing the bank marker of $8000 at $0300+X and the one of $C000 at $0330+X, calling the
/// bank's routine (which counts at $0310+bank) and storing CHR $0000, read through $2007, at
/// $0320+X. It ends looping at the address it returns.
fn walk(banks: usize) -> (Vec<u8>, u16) {
    let mut a = Asm(Vec::new());
    a.init();
    a.0.extend([0xA2, 0x00]); // LDX #$00
    let step = a.here();
    a.0.extend([0x8A, 0x0A, 0x0A, 0x0A, 0x0A]); // TXA ASL ASL ASL ASL
    a.0.extend([0x86, 0x00, 0x05, 0x00, 0xA8]); // STX $00 ORA $00 TAY: latch X * $11
    a.0.extend([0xB9, 0x00, 0xFE, 0x99, 0x00, 0xFE]); // LDA $FE00,Y STA $FE00,Y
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
    (prg(banks, &a.0), end)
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

/// The CIRAM pages of the four nametables.
fn nametables(m: &Mapper) -> [u8; 4] {
    std::array::from_fn(|t| match m.nametable(t as u16) {
        Nametable::Ciram(page) => page,
        Nametable::Board => panic!("nametable {t} on the board"),
    })
}

#[test]
fn program_switches_banks_and_reads_them() {
    // Mapper 70 takes 16 PRG banks, mapper 152 8.
    for (mapper, banks, name) in [(70, 16, "Bandai 74161/32"), (152, 8, "Bandai 74161/32 (one-screen)")] {
        let (prg, end) = walk(banks);
        let mut nes = Nes::new(&cart(mapper, &prg, &chr(16))).unwrap();
        assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (u16::from(mapper), name));
        let last = banks as u8 - 1;
        assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((0, last), 0), "mapper {mapper}: power-on banks");
        for _ in 0..100_000 {
            if nes.cpu.pc == end {
                break;
            }
            nes.step();
        }
        assert_eq!(nes.cpu.pc, end, "mapper {mapper}: program did not finish");
        for b in 0..banks as u16 {
            assert_eq!(nes.bus.peek(0x0300 + b), b as u8, "mapper {mapper}: PRG bank marker {b}");
            assert_eq!(nes.bus.peek(0x0310 + b), 1, "mapper {mapper}: routine in PRG bank {b}");
            assert_eq!(nes.bus.peek(0x0320 + b), b as u8, "mapper {mapper}: CHR bank {b}");
            assert_eq!(nes.bus.peek(0x0330 + b), last, "mapper {mapper}: $C000 stays on the last bank");
        }
    }
}

#[test]
fn latch_selects_the_banks_and_the_mirroring() {
    // Mapper 70, PPPP CCCC: the mirroring stays the header's.
    let mut nes = Nes::new(&cart(70, &prg(16, &[]), &chr(16))).unwrap();
    assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), (Mirroring::Vertical, [0, 1, 0, 1]));
    select(&mut nes, 0xF7);
    assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((15, 15), 7));
    select(&mut nes, 0x5A);
    assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((5, 15), 10));
    assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), (Mirroring::Vertical, [0, 1, 0, 1]));
    // Writes below $8000 do nothing.
    nes.bus.write_access(0x6000, 0x33);
    nes.bus.write_access(0x5000, 0x33);
    assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((5, 15), 10));

    // Mapper 152, MPPP CCCC: bit 7 selects the CIRAM page of all four nametables.
    let mut nes = Nes::new(&cart(152, &prg(8, &[]), &chr(16))).unwrap();
    assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), (Mirroring::SingleScreenLow, [0; 4]));
    select(&mut nes, 0x80);
    assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((0, 7), 0));
    assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), (Mirroring::SingleScreenHigh, [1; 4]));
    select(&mut nes, 0xF7);
    assert_eq!((prg_banks(&nes), chr_bank(&nes), nes.bus.mapper.mirroring()), ((7, 7), 7, Mirroring::SingleScreenHigh));
    select(&mut nes, 0x5A);
    assert_eq!((prg_banks(&nes), chr_bank(&nes), nes.bus.mapper.mirroring()), ((5, 7), 10, Mirroring::SingleScreenLow));
    assert_eq!(nametables(&nes.bus.mapper), [0; 4]);

    // 32 KiB of PRG-ROM and 16 KiB of CHR-ROM keep one bank bit each.
    for mapper in [70, 152] {
        let mut small = Nes::new(&cart(mapper, &prg(2, &[]), &chr(2))).unwrap();
        assert_eq!(prg_banks(&small), (0, 1));
        select(&mut small, 0x37);
        assert_eq!((prg_banks(&small), chr_bank(&small)), ((1, 1), 1), "mapper {mapper}");
        select(&mut small, 0x26);
        assert_eq!((prg_banks(&small), chr_bank(&small)), ((0, 1), 0), "mapper {mapper}");
    }
}

#[test]
fn the_header_selects_the_board() {
    let (p, c) = (prg(8, &[]), chr(8));
    // Mapper, header mirroring bits, and the fixed mirroring expected (None: one screen).
    for (mapper, flags6, fixed) in [
        (70, 0x00, Some((Mirroring::Horizontal, [0, 0, 1, 1]))),
        (70, 0x01, Some((Mirroring::Vertical, [0, 1, 0, 1]))),
        // The four-screen bit, which images of mapper 152's board had before it was assigned.
        (70, 0x08, None),
        // Mapper 152 ignores the header's mirroring.
        (152, 0x00, None),
        (152, 0x01, None),
        (152, 0x08, None),
    ] {
        let what = format!("mapper {mapper}, flags 6 ${flags6:02X}");
        let mut nes = Nes::new(&Cartridge::from_bytes(&image_with(mapper, &p, &c, flags6)).unwrap()).unwrap();
        let name = if fixed.is_some() { "Bandai 74161/32" } else { "Bandai 74161/32 (one-screen)" };
        assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (u16::from(mapper), name), "{what}");
        let one_screen = ((Mirroring::SingleScreenLow, [0; 4]), (Mirroring::SingleScreenHigh, [1; 4]));
        let (clear, set) = fixed.map_or(one_screen, |fixed| (fixed, fixed));
        assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), clear, "{what}: power-on");
        select(&mut nes, 0x80);
        assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), set, "{what}: bit 7 set");
        select(&mut nes, 0x7F);
        assert_eq!((nes.bus.mapper.mirroring(), nametables(&nes.bus.mapper)), clear, "{what}: bit 7 clear");
    }
    // iNES 1.0 headers.
    for (flags6, name) in [(0x61, "Bandai 74161/32"), (0x68, "Bandai 74161/32 (one-screen)")] {
        let mut img = vec![b'N', b'E', b'S', 0x1A, 8, 8, flags6, 0x40, 0, 0, 0, 0, 0, 0, 0, 0];
        img.extend_from_slice(&p);
        img.extend_from_slice(&c);
        let m = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
        assert_eq!((m.number(), m.name()), (70, name), "iNES flags 6 ${flags6:02X}");
    }
}

#[test]
fn bus_conflicts_and_the_latch() {
    let mut nes = Nes::new(&cart(152, &prg(8, &[]), &chr(16))).unwrap();
    // $FEB4 holds $B4: writing $FF there latches $B4.
    nes.bus.write_access(0xFEB4, 0xFF);
    assert_eq!((prg_banks(&nes), chr_bank(&nes), nes.bus.mapper.mirroring()), ((3, 7), 4, Mirroring::SingleScreenHigh));
    nes.bus.write_access(0xFEB4, 0x7E);
    assert_eq!((prg_banks(&nes), chr_bank(&nes), nes.bus.mapper.mirroring()), ((3, 7), 4, Mirroring::SingleScreenLow));
    // $8000 holds the number of the bank shown there, which the write is ANDed with.
    nes.bus.write_access(0x8000, 0xFF);
    assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((0, 7), 3));
    nes.bus.write_access(0xC000, 0xF5);
    assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((0, 7), 5), "$F5 & 7");
}

#[test]
fn a_16_kib_image_shows_at_both_windows() {
    for mapper in [70, 152] {
        let mut nes = Nes::new(&cart(mapper, &prg(1, &[]), &chr(4))).unwrap();
        assert_eq!(prg_banks(&nes), (0, 0));
        select(&mut nes, 0x72);
        assert_eq!((prg_banks(&nes), chr_bank(&nes)), ((0, 0), 2), "mapper {mapper}");
    }
}

#[test]
fn unsupported_headers_are_rejected() {
    // PRG-ROM: powers of two from 16 KiB, to 256 KiB on mapper 70 and 128 KiB on mapper 152
    // (and on mapper 70 with the four-screen bit, which is its board).
    for (mapper, flags6, max) in [(70, 0x01, 16usize), (152, 0, 8), (70, 0x08, 8)] {
        let what = format!("mapper {mapper}, flags 6 ${flags6:02X}");
        let image = |units: usize, chr: &[u8]| image_with(mapper, &vec![0; units * 0x4000], chr, flags6);
        for units in (0..).map(|b| 1 << b).take_while(|&u| u <= max) {
            assert!(
                Mapper::new(&Cartridge::from_bytes(&image(units, &chr(4))).unwrap()).is_ok(),
                "{what}: {units} banks"
            );
        }
        for units in [3usize, 6, 2 * max] {
            let err = Mapper::new(&Cartridge::from_bytes(&image(units, &chr(4))).unwrap()).unwrap_err();
            assert!(err.to_string().contains("PRG-ROM must be"), "{what}: {} KiB: {err}", units * 16);
        }
        // CHR: up to 128 KiB.
        let err = Mapper::new(&Cartridge::from_bytes(&image(4, &chr(32))).unwrap()).unwrap_err();
        assert!(err.to_string().contains("8 to 128 KiB of CHR"), "{what}: 256 KiB: {err}");
    }
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = Nes::new(&cart(70, &prg(4, &[]), &[])).unwrap();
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
fn save_state_restores_the_latch() {
    let mut nes = Nes::new(&cart(152, &prg(4, &[]), &chr(4))).unwrap();
    select(&mut nes, 0xB3);
    let state = nes.save_state();
    select(&mut nes, 0x12);
    assert_eq!((prg_banks(&nes), chr_bank(&nes), nes.bus.mapper.mirroring()), ((1, 3), 2, Mirroring::SingleScreenLow));
    nes.load_state(&state).unwrap();
    assert_eq!((prg_banks(&nes), chr_bank(&nes), nes.bus.mapper.mirroring()), ((3, 3), 3, Mirroring::SingleScreenHigh));
    assert_eq!(nes.bus.read_access(0x8001), 0xEE, "PRG mapping restored");
    nes.power_on();
    assert_eq!((prg_banks(&nes), chr_bank(&nes), nes.bus.mapper.mirroring()), ((0, 3), 0, Mirroring::SingleScreenLow));
}

// ---------------------------------------------------------------------- rendering

const RED: u16 = 0x16;
const GREEN: u16 = 0x2A;

/// A program that fills CIRAM page 0 with tile $00 in palette 0 (red) and page 1 with tile
/// $FF in palette 3 (green), scrolls by half a screen so that the left half shows nametable
/// $2000 and the right half $2400, turns the background on, and then switches the latch in a
/// loop of varying length, so that the switches of the page and the CHR bank land anywhere in
/// the lines, and PRG switches change the routine it calls (which counts at $0310+bank).
fn render_program() -> Vec<u8> {
    let mut a = Asm(Vec::new());
    a.init();
    // 32 bytes from $FC00 to the palettes.
    a.0.extend([0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, 0xA2, 0x00]);
    let copy = a.here();
    a.0.extend([0xBD, 0x00, 0xFC, 0x8D, 0x07, 0x20, 0xE8, 0xE0, 0x20]); // LDA $FC00,X STA $2007 INX CPX #32
    a.branch(BNE, copy);
    // Bit 7 set shows page 1 at $2400 on mapper 152 (and vertical mirroring does on mapper
    // 70), and clear page 0 at $2000.
    for (latch, nametable, fill) in [(0x80u8, 0x24u8, 0xFFu8), (0x00, 0x20, 0x00)] {
        a.select(latch);
        a.0.extend([0xA9, nametable, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]);
        a.0.extend([0xA9, fill, 0xA2, 0x00, 0xA0, 0x04]); // LDA #fill LDX #0 LDY #4
        let fill = a.here();
        a.0.extend([0x8D, 0x07, 0x20, 0xE8]); // STA $2007 INX
        a.branch(BNE, fill);
        a.0.push(0x88); // DEY
        a.branch(BNE, fill);
    }
    // Scroll 128, 0 from nametable $2000, background on.
    a.0.extend([0xA9, 0x80, 0x8D, 0x05, 0x20, 0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20]);
    a.0.extend([0xA9, 0x0A, 0x8D, 0x01, 0x20]);
    let main = a.here();
    // INX TXA AND #$1F TAY LDA $FD00,Y TAY: the next latch value from the sequence table.
    a.0.extend([0xE8, 0x8A, 0x29, 0x1F, 0xA8, 0xB9, 0x00, 0xFD, 0xA8]);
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
    for p in 0..8 {
        let color = if p % 4 == 3 { GREEN } else { RED } as u8;
        fixed[0x3C00 + 4 * p..][..4].copy_from_slice(&[0x0F, color, color, color]);
    }
    // Latch values: the page alternates, the PRG bank goes round 0-3 and the CHR bank round
    // 0-3 more slowly.
    for i in 0..32u8 {
        fixed[0x3D00 + usize::from(i)] = (i & 1) << 7 | (i >> 1 & 3) << 4 | (i >> 3 & 3);
    }
    prg
}

#[test]
fn mid_frame_switches_render_like_dot_by_dot() {
    for mapper in [152, 70] {
        let cart = cart(mapper, &render_program(), &chr(4));
        let what = format!("mapper {mapper}");
        let mut fast = Nes::new(&cart).unwrap();
        let mut dots = Nes::new(&cart).unwrap();
        dots.bus.ppu.fast_path = false;
        // Caught up at every dot: a write that switches the CHR bank or the page without
        // catching the PPU up first would show here.
        let mut lockstep = Nes::new(&cart).unwrap();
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
        for b in 0..4 {
            assert!(fast.bus.peek(0x0310 + b) != 0, "{what}: the loop ran in bank {b}");
        }
        // Lines in page 0 only (mapper 152's page 0) and lines showing page 1, which mapper 70's
        // vertical mirroring shows on the right of every line.
        let lines: Vec<(bool, bool)> = fast
            .frame_buffer()
            .chunks(256)
            .map(|line| (line.iter().any(|&p| p & 0x3F == RED), line.iter().any(|&p| p & 0x3F == GREEN)))
            .collect();
        let page0_only = lines.iter().filter(|&&(red, green)| red && !green).count();
        let page1 = lines.iter().filter(|&&(_, green)| green).count();
        if mapper == 152 {
            assert!(page0_only > 0, "{what}: no page 0 line");
            assert!(page1 > 50, "{what}: few page 1 lines ({page1})");
        } else {
            assert_eq!(page0_only, 0, "{what}: lines without page 1");
            assert!(page1 > 200, "{what}: few page 1 lines ({page1})");
        }
    }
}
