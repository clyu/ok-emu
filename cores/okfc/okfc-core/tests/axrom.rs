//! Mapper 7 (AxROM): 32 KiB bank switching under running code, the nametable page, bus
//! conflicts, header checks, save states, and mid-frame nametable switches rendered in
//! batches like dot by dot, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::Mapper;

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// NES 2.0 AxROM image with 8 KiB CHR-RAM. The header asks for vertical mirroring, which
/// the board ignores.
fn image(prg: &[u8], submapper: u8) -> Vec<u8> {
    let units = (prg.len() / 0x4000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, units, 0, 0x71, 0x08, submapper << 4, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img
}

fn cart(prg: &[u8], submapper: u8) -> Cartridge {
    Cartridge::from_bytes(&image(prg, submapper)).unwrap()
}

/// `banks` 32 KiB banks, each starting with its number followed by a routine `LDA #$40+bank;
/// STA $0310,X; RTS` at $8001. Every bank holds the same `code` at $E000 (a bank switch
/// replaces the code doing it), a table at $FF00 with `table[n] = n` (bank writes free of bus
/// conflicts), and vectors: reset to $E000, NMI and IRQ to `rti` (an RTI is placed there).
fn prg(banks: usize, code: &[u8], rti: u16) -> Vec<u8> {
    let mut prg = vec![0xEA; banks * 0x8000];
    for (b, bank) in prg.chunks_mut(0x8000).enumerate() {
        bank[0] = b as u8;
        bank[1..7].copy_from_slice(&[0xA9, 0x40 + b as u8, 0x9D, 0x10, 0x03, 0x60]);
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

/// A program at $E000 that selects each bank in turn and calls its routine, storing the
/// bank markers at $0300 (and the routines store at $0310). It ends looping at $E016.
fn walk(banks: usize) -> Vec<u8> {
    let mut code = [
        0xA2, 0x00, // E000 LDX #$00
        0xBD, 0x00, 0xFF, // E002 LDA $FF00,X
        0x9D, 0x00, 0xFF, // E005 STA $FF00,X   ; select bank X: execution goes on in bank X
        0xAD, 0x00, 0x80, // E008 LDA $8000
        0x9D, 0x00, 0x03, // E00B STA $0300,X
        0x20, 0x01, 0x80, // E00E JSR $8001
        0xE8, // E011 INX
        0xE0, 0x00, // E012 CPX #banks
        0xD0, 0xEC, // E014 BNE $E002
        0x4C, 0x16, 0xE0, // E016 JMP $E016
    ];
    code[19] = banks as u8;
    prg(banks, &code, 0xE019)
}

/// The latch as a program would write it, at the table entry that holds the same value.
fn select(nes: &mut Nes, value: u8) {
    nes.bus.write_access(0xFF00 + u16::from(value), value);
}

/// The bank marker at $8000.
fn bank(nes: &Nes) -> u8 {
    nes.bus.peek(0x8000)
}

/// Write a byte of PPU memory through $2006/$2007.
fn ppu_write(nes: &mut Nes, addr: u16, v: u8) {
    nes.bus.write_access(0x2006, (addr >> 8) as u8);
    nes.bus.write_access(0x2006, addr as u8);
    nes.bus.write_access(0x2007, v);
}

/// PPU memory as the PPU sees it.
fn ppu_peek(nes: &Nes, addr: u16) -> u8 {
    nes.bus.ppu.peek_vram(&nes.bus.mapper, addr)
}

#[test]
fn program_switches_banks_and_calls_into_them() {
    const BANKS: usize = 8;
    let mut nes = Nes::new(&cart(&walk(BANKS), 0)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (7, "AxROM"));
    // Power-on state: bank 0 in all of $8000-$FFFF.
    assert_eq!((nes.bus.peek(0x8000), nes.bus.peek(0xC001)), (0, 0xEA));
    for _ in 0..10_000 {
        if nes.cpu.pc == 0xE016 {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, 0xE016, "program did not finish");
    for b in 0..BANKS as u16 {
        assert_eq!(nes.bus.peek(0x0300 + b), b as u8, "bank marker {b}");
        assert_eq!(nes.bus.peek(0x0310 + b), 0x40 + b as u8, "routine in bank {b}");
    }
}

#[test]
fn latch_selects_the_bank_and_the_nametable_page() {
    let mut nes = Nes::new(&cart(&walk(8), 0)).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenLow, "the header's mirroring is ignored");
    select(&mut nes, 0x13);
    assert_eq!((bank(&nes), nes.bus.mapper.mirroring()), (3, Mirroring::SingleScreenHigh));
    // Bits 5-7 are not connected.
    select(&mut nes, 0xE5);
    assert_eq!((bank(&nes), nes.bus.mapper.mirroring()), (5, Mirroring::SingleScreenLow));
    // Bit 3 wraps at the bank count on 256 KiB, and selects the upper half of 512 KiB.
    select(&mut nes, 0x0B);
    assert_eq!(bank(&nes), 3);
    let mut big = Nes::new(&cart(&walk(16), 0)).unwrap();
    select(&mut big, 0x1B);
    assert_eq!((bank(&big), big.bus.mapper.mirroring()), (11, Mirroring::SingleScreenHigh));
    // Writes below $8000 do nothing.
    nes.bus.write_access(0x6000, 0x12);
    assert_eq!((bank(&nes), nes.bus.mapper.mirroring()), (3, Mirroring::SingleScreenLow));
}

#[test]
fn bus_conflicts_only_on_submapper_2() {
    // $FF01 holds 1: writing $17 there latches $17 & 1 = 1 with bus conflicts.
    for (submapper, expected) in [
        (0, (7, Mirroring::SingleScreenHigh)),
        (1, (7, Mirroring::SingleScreenHigh)),
        (2, (1, Mirroring::SingleScreenLow)),
    ] {
        let mut nes = Nes::new(&cart(&walk(8), submapper)).unwrap();
        nes.bus.write_access(0xFF01, 0x17);
        assert_eq!((bank(&nes), nes.bus.mapper.mirroring()), expected, "submapper {submapper}");
    }
    // A conflict can clear the nametable bit while it is set.
    let mut nes = Nes::new(&cart(&walk(8), 2)).unwrap();
    select(&mut nes, 0x12);
    assert_eq!((bank(&nes), nes.bus.mapper.mirroring()), (2, Mirroring::SingleScreenHigh));
    nes.bus.write_access(0xFF03, 0x13);
    assert_eq!((bank(&nes), nes.bus.mapper.mirroring()), (3, Mirroring::SingleScreenLow));
}

#[test]
fn all_nametables_show_the_selected_page() {
    let mut nes = Nes::new(&cart(&walk(8), 0)).unwrap();
    ppu_write(&mut nes, 0x2005, 0xA0);
    select(&mut nes, 0x10);
    ppu_write(&mut nes, 0x2C05, 0xB1);
    for nt in [0x2000u16, 0x2400, 0x2800, 0x2C00] {
        assert_eq!(ppu_peek(&nes, nt + 5), 0xB1, "page 1 at ${nt:04X}");
    }
    select(&mut nes, 0x00);
    for nt in [0x2000u16, 0x2400, 0x2800, 0x2C00, 0x3000] {
        assert_eq!(ppu_peek(&nes, nt + 5), 0xA0, "page 0 at ${nt:04X}");
    }
    // CHR-RAM is unbanked.
    ppu_write(&mut nes, 0x1234, 0x77);
    select(&mut nes, 0x05);
    assert_eq!((ppu_peek(&nes, 0x1234), nes.bus.mapper.chr_peek(0x1234)), (0x77, 0x77));
}

#[test]
fn a_16_kib_image_is_mirrored() {
    let mut prg = vec![0xEA; 0x4000];
    prg[0] = 0x5A;
    prg[0x3FFC..].copy_from_slice(&[0x00, 0xC0, 0x00, 0xC0]);
    let mut nes = Nes::new(&cart(&prg, 0)).unwrap();
    assert_eq!((nes.bus.peek(0x8000), nes.bus.peek(0xC000)), (0x5A, 0x5A));
    nes.bus.write_access(0x8000, 0x17);
    assert_eq!((nes.bus.peek(0x8000), nes.bus.peek(0xC000)), (0x5A, 0x5A));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh);
}

#[test]
fn unsupported_headers_are_rejected() {
    // 16 KiB, or 32 KiB units up to 512 KiB.
    for units in [1usize, 2, 4, 6, 32] {
        assert!(Mapper::new(&cart(&vec![0; units * 0x4000], 0)).is_ok(), "{} KiB", units * 16);
    }
    for units in [3usize, 5, 34, 64] {
        let err = Mapper::new(&cart(&vec![0; units * 0x4000], 0)).unwrap_err();
        assert!(err.to_string().contains("AxROM PRG-ROM"), "{} KiB: {err}", units * 16);
    }
}

#[test]
fn save_state_restores_the_bank_and_the_page() {
    let mut nes = Nes::new(&cart(&walk(8), 0)).unwrap();
    select(&mut nes, 0x13);
    ppu_write(&mut nes, 0x0010, 0x99);
    let state = nes.save_state();
    select(&mut nes, 0x05);
    ppu_write(&mut nes, 0x0010, 0x11);
    nes.load_state(&state).unwrap();
    assert_eq!((bank(&nes), nes.bus.mapper.mirroring()), (3, Mirroring::SingleScreenHigh));
    assert_eq!(nes.bus.read_access(0x8001), 0xA9);
    assert_eq!(ppu_peek(&nes, 0x0010), 0x99, "CHR-RAM");
}

// ---------------------------------------------------------------------- rendering

const RED: u16 = 0x16;
const GREEN: u16 = 0x2A;

/// A program that fills nametable page 0 with a red tile and page 1 with a green one, turns
/// the background on and then switches banks and the page in a loop of varying length, so
/// that the switches land anywhere in the lines. On a board with bus conflicts (`conflicts`), the
/// loop writes the page bit always set and lets the ROM byte clear it.
fn render_program(conflicts: bool) -> Vec<u8> {
    let mut c: Vec<u8> = Vec::new();
    let here = |c: &Vec<u8>| 0xE000 + c.len() as u16;
    let branch = |c: &mut Vec<u8>, op: u8, target: u16| {
        let next = 0xE000 + c.len() as u16 + 2;
        c.extend([op, target.wrapping_sub(next) as u8]);
    };
    c.extend([0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    c.extend([0xA9, 0x00, 0x8D, 0x00, 0x20, 0x8D, 0x01, 0x20]); // rendering off
    for _ in 0..2 {
        let vbl = here(&c);
        c.extend([0x2C, 0x02, 0x20]); // BIT $2002
        branch(&mut c, BPL, vbl);
    }
    // 32 bytes each: the palettes from $FE20, tiles 1 and 2 to CHR-RAM $0010 from $FE00.
    for (ppu, table) in [(0x3F00u16, 0xFE20u16), (0x0010, 0xFE00)] {
        let [lo, hi] = ppu.to_le_bytes();
        c.extend([0xA9, hi, 0x8D, 0x06, 0x20, 0xA9, lo, 0x8D, 0x06, 0x20, 0xA2, 0x00]);
        let copy = here(&c);
        let [lo, hi] = table.to_le_bytes();
        c.extend([0xBD, lo, hi, 0x8D, 0x07, 0x20, 0xE8, 0xE0, 0x20]); // LDA t,X STA $2007 INX CPX #32
        branch(&mut c, BNE, copy);
    }
    // Page 0 full of tile 1, page 1 full of tile 2 (attributes included; the palettes match).
    for (latch, tile) in [(0x00u8, 1u8), (0x10, 2)] {
        c.extend([0xA9, latch, 0x8D, latch, 0xFF]); // LDA #latch STA $FF00+latch
        c.extend([0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]);
        c.extend([0xA9, tile, 0xA2, 0x00, 0xA0, 0x04]); // LDA #tile LDX #0 LDY #4
        let fill = here(&c);
        c.extend([0x8D, 0x07, 0x20, 0xE8]); // STA $2007 INX
        branch(&mut c, BNE, fill);
        c.push(0x88); // DEY
        branch(&mut c, BNE, fill);
    }
    // Scroll 0, background on.
    c.extend([0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20]);
    c.extend([0xA9, 0x0A, 0x8D, 0x01, 0x20]);
    let main = here(&c);
    // INX TXA AND #$1F TAY LDA $FD00,Y TAY: the next latch value from the sequence table.
    c.extend([0xE8, 0x8A, 0x29, 0x1F, 0xA8, 0xB9, 0x00, 0xFD, 0xA8]);
    // LDA $FF00,Y (ORA #$10) STA $FF00,Y
    c.extend([0xB9, 0x00, 0xFF]);
    if conflicts {
        c.extend([0x09, 0x10]);
    }
    c.extend([0x99, 0x00, 0xFF]);
    c.extend([0x8A, 0x29, 0x1F, 0xA8, 0xC8]); // TXA AND #$1F TAY INY: wait 1-32 rounds
    let delay = here(&c);
    c.push(0x88); // DEY
    branch(&mut c, BNE, delay);
    let [lo, hi] = main.to_le_bytes();
    c.extend([0x4C, lo, hi]);
    let rti = here(&c);
    c.push(0x40);

    let mut prg = prg(4, &c, rti);
    for bank in prg.chunks_mut(0x8000) {
        // Latch values: the page alternates, the bank goes round 0-3.
        for i in 0..32 {
            bank[0x7D00 + i] = ((i as u8 & 1) << 4) | (i as u8 >> 1 & 3);
        }
        // Tile 1 in colour 1, tile 2 in colour 2.
        bank[0x7E00..0x7E08].fill(0xFF);
        bank[0x7E18..0x7E20].fill(0xFF);
        for p in 0..8 {
            bank[0x7E20 + 4 * p..][..4].copy_from_slice(&[0x0F, RED as u8, GREEN as u8, 0x30]);
        }
    }
    prg
}

#[test]
fn mid_frame_page_switches_render_like_dot_by_dot() {
    for (submapper, conflicts) in [(0, false), (2, true)] {
        let cart = cart(&render_program(conflicts), submapper);
        let what = format!("submapper {submapper}");
        let mut fast = Nes::new(&cart).unwrap();
        let mut dots = Nes::new(&cart).unwrap();
        dots.bus.ppu.fast_path = false;
        // Caught up at every dot: a write that moves the page without catching the PPU up
        // first would show here.
        let mut lockstep = Nes::new(&cart).unwrap();
        lockstep.bus.set_ppu_lockstep(true);
        for frame in 0..6 {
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
        // Both pages show, and some lines switch pages in the middle.
        let lines: Vec<(bool, bool)> = fast
            .frame_buffer()
            .chunks(256)
            .map(|line| (line.iter().any(|&p| p & 0x3F == RED), line.iter().any(|&p| p & 0x3F == GREEN)))
            .collect();
        let split = lines.iter().filter(|&&(red, green)| red && green).count();
        assert!(lines.iter().any(|&(red, green)| red && !green), "{what}: no page 0 line");
        assert!(lines.iter().any(|&(red, green)| green && !red), "{what}: no page 1 line");
        assert!(split > 100, "{what}: only {split} lines switch pages");
    }
}
