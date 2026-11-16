//! Mapper 13 (CPROM): the CHR-RAM page at PPU $1000 and the fixed first page at $0000, the
//! latch bits and its address range, AND-type bus conflicts, header checks, save states, and
//! mid-frame page switches rendered in batches like dot by dot, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::{Mapper, MapperSnapshot};

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// Mapper 13 image with vertical mirroring: NES 2.0 with the CHR-RAM shift count `chr_ram`
/// (8: 16 KiB, as on the board), or iNES 1.0 if `chr_ram` is `None`.
fn image_with(prg: &[u8], chr: &[u8], chr_ram: Option<u8>) -> Vec<u8> {
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let (flags7, shift) = match chr_ram {
        Some(shift) => (0x08, shift),
        None => (0x00, 0),
    };
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, 0xD1, flags7, 0, 0, 0, shift];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

/// A board like Videomation's: NES 2.0, 16 KiB of CHR-RAM.
fn cart(prg: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image_with(prg, &[], Some(8))).unwrap()
}

/// 32 KiB of $FF, which bus conflicts leave alone, except the table `00 01 02 03` at $8000
/// that Videomation writes the latch through, and `code` at $8010, to which the reset vector
/// points; NMI and IRQ point to an RTI after `code`.
fn prg(code: &[u8]) -> Vec<u8> {
    let mut prg = vec![0xFF; 0x8000];
    prg[..4].copy_from_slice(&[0, 1, 2, 3]);
    prg[0x10..][..code.len()].copy_from_slice(code);
    let rti = 0x8010 + code.len() as u16;
    prg[usize::from(rti) - 0x8000] = 0x40;
    let [lo, hi] = rti.to_le_bytes();
    prg[0x7FFA..].copy_from_slice(&[lo, hi, 0x10, 0x80, lo, hi]);
    prg
}

/// Code assembled at $8010.
struct Asm(Vec<u8>);

impl Asm {
    fn here(&self) -> u16 {
        0x8010 + self.0.len() as u16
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

    /// Set the PPU address to `$hi00`.
    fn ppu_addr(&mut self, hi: u8) {
        self.0.extend([0xA9, hi, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]);
    }

    /// Select page `page` through the table at $8000: `LDA #page; STA $8000+page`.
    fn select(&mut self, page: u8) {
        self.0.extend([0xA9, page, 0x8D, page, 0x80]);
    }

    /// Fill the 256 tiles of PPU $1000-$1FFF with bit plane 0 all `lo` and plane 1 all `hi`.
    fn fill_tiles(&mut self, lo: u8, hi: u8) {
        self.ppu_addr(0x10);
        self.0.extend([0xA0, 0x00]); // LDY #0
        let tile = self.here();
        for plane in [lo, hi] {
            self.0.extend([0xA2, 0x08, 0xA9, plane]); // LDX #8 LDA #plane
            let row = self.here();
            self.0.extend([0x8D, 0x07, 0x20, 0xCA]); // STA $2007 DEX
            self.branch(BNE, row);
        }
        self.0.push(0x88); // DEY
        self.branch(BNE, tile);
    }

    /// Fill `pages` 256-byte pages of PPU memory from `$hi00` with `value`.
    fn fill(&mut self, hi: u8, value: u8, pages: u8) {
        self.ppu_addr(hi);
        self.0.extend([0xA9, value, 0xA2, 0x00, 0xA0, pages]); // LDA #value LDX #0 LDY #pages
        let fill = self.here();
        self.0.extend([0x8D, 0x07, 0x20, 0xE8]); // STA $2007 INX
        self.branch(BNE, fill);
        self.0.push(0x88); // DEY
        self.branch(BNE, fill);
    }
}

/// Write the latch as a program would.
fn latch(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

/// The page shown at PPU $1000, from the byte each page holds at its offset $0FFF.
fn page_shown(nes: &Nes) -> u8 {
    nes.bus.mapper.ppu_peek(0x1FFF)
}

/// A console whose four pages hold their number at offset $0FFF.
fn marked() -> Nes {
    let mut nes = Nes::new(&cart(&prg(&[]))).unwrap();
    for page in 0..4u8 {
        nes.bus.mapper.chr_poke(usize::from(page) * 0x1000 + 0xFFF, page);
    }
    nes
}

#[test]
fn latch_selects_the_page_at_1000() {
    let mut nes = marked();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (13, "CPROM"));
    assert_eq!((nes.bus.mapper.chr_len(), nes.bus.mapper.mirroring()), (0x4000, Mirroring::Vertical));
    assert_eq!(page_shown(&nes), 0, "power-on");
    // Bits 0-1 select the page; the others do nothing.
    for (value, page) in [(0x01, 1), (0xFE, 2), (0x07, 3), (0x04, 0), (0x83, 3), (0x40, 0)] {
        latch(&mut nes, 0x9000, value);
        assert_eq!(page_shown(&nes), page, "${value:02X}");
    }
    // The latch answers anywhere in $8000-$FFFF (where the ROM holds $FF), and nowhere else.
    for addr in [0x8004, 0xBFFF, 0xC000, 0xFFF0] {
        latch(&mut nes, 0x9000, 0x00);
        latch(&mut nes, addr, 0x02);
        assert_eq!(page_shown(&nes), 2, "${addr:04X}");
    }
    for addr in [0x7FFF, 0x6000, 0x5000, 0x4020] {
        nes.bus.write_access(addr, 0x01);
        assert_eq!(page_shown(&nes), 2, "${addr:04X}");
    }
}

#[test]
fn pattern_table_0000_always_shows_the_first_page() {
    let mut nes = Nes::new(&cart(&prg(&[]))).unwrap();
    for page in 0..4u8 {
        latch(&mut nes, 0x9000, page);
        nes.bus.mapper.ppu_write(0x1123, 0x40 | page);
        nes.bus.mapper.ppu_write(0x0456, 0x50 | page);
        assert_eq!(nes.bus.mapper.ppu_peek(0x1123), 0x40 | page);
    }
    for page in 0..4usize {
        assert_eq!(nes.bus.mapper.chr_peek(page * 0x1000 + 0x123), 0x40 | page as u8, "page {page}");
    }
    // Every write to $0000 went to the first page; page 0 at $1000 is that same RAM.
    assert_eq!(nes.bus.mapper.chr_peek(0x0456), 0x53);
    latch(&mut nes, 0x9000, 0);
    assert_eq!((nes.bus.mapper.ppu_peek(0x0123), nes.bus.mapper.ppu_peek(0x1456)), (0x40, 0x53));

    // The view the batched renderer reads agrees with the PPU's reads for every page.
    for page in 0..4usize {
        for offset in (0..0x4000).step_by(7) {
            nes.bus.mapper.chr_poke(offset, (offset * 13 + offset / 0x1000) as u8);
        }
        latch(&mut nes, 0x9000, page as u8);
        let view = nes.bus.mapper.chr_view();
        for addr in 0..0x2000u16 {
            assert_eq!(view.read(addr), nes.bus.mapper.ppu_peek(addr), "page {page}, PPU ${addr:04X}");
        }
    }
}

#[test]
fn bus_conflicts_and_the_rom_byte() {
    let mut nes = marked();
    // The written value is ANDed with the ROM byte at the address: the table at $8000 holds
    // each value itself.
    for page in 0..4u8 {
        latch(&mut nes, 0x8000 + u16::from(page), page);
        assert_eq!(page_shown(&nes), page, "table entry {page}");
    }
    latch(&mut nes, 0x8001, 0x03);
    assert_eq!(page_shown(&nes), 1, "$03 & $01");
    latch(&mut nes, 0x8002, 0x03);
    assert_eq!(page_shown(&nes), 2, "$03 & $02");
    latch(&mut nes, 0x8000, 0x03);
    assert_eq!(page_shown(&nes), 0, "$03 & $00");
}

#[test]
fn a_16_kib_image_shows_at_both_halves() {
    let p = prg(&[]);
    let mut half = p[0x4000..].to_vec();
    half[..4].copy_from_slice(&[0, 1, 2, 3]);
    let mut nes = Nes::new(&cart(&half)).unwrap();
    for page in 0..4usize {
        nes.bus.mapper.chr_poke(page * 0x1000 + 0xFFF, page as u8);
    }
    assert_eq!((nes.bus.peek(0x8002), nes.bus.peek(0xC002)), (2, 2));
    assert_eq!((nes.bus.peek(0xBFFC), nes.bus.peek(0xFFFC)), (0x10, 0x10));
    // $C001 holds 1 too, so the conflict there leaves 1 of $03.
    latch(&mut nes, 0xC001, 0x03);
    assert_eq!(page_shown(&nes), 1);
}

#[test]
fn unsupported_headers_are_rejected() {
    let p = prg(&[]);
    // PRG-ROM: 16 or 32 KiB.
    assert!(Mapper::new(&cart(&p[..0x4000])).is_ok(), "16 KiB");
    for len in [0x10000, 0xC000] {
        let err = Mapper::new(&cart(&vec![0; len])).unwrap_err();
        assert!(err.to_string().contains("CPROM PRG-ROM"), "{} KiB: {err}", len / 1024);
    }
    // CHR is the board's 16 KiB of RAM, whatever the header says; no CHR-ROM.
    for (chr_ram, what) in [(None, "iNES 1.0"), (Some(7), "8 KiB in the header"), (Some(0), "none in the header")] {
        let m = Mapper::new(&Cartridge::from_bytes(&image_with(&p, &[], chr_ram)).unwrap()).unwrap();
        assert_eq!(m.chr_len(), 0x4000, "{what}");
    }
    let err = Mapper::new(&Cartridge::from_bytes(&image_with(&p, &[0x55; 0x4000], Some(0))).unwrap()).unwrap_err();
    assert!(err.to_string().contains("CPROM has CHR-RAM"), "{err}");
}

#[test]
fn chr_ram_and_save_states() {
    let mut nes = marked();
    latch(&mut nes, 0x9000, 2);
    nes.bus.mapper.ppu_write(0x1010, 0x42);
    let state = nes.save_state();
    latch(&mut nes, 0x9000, 1);
    nes.bus.mapper.chr_poke(0x2010, 0xEE);
    assert_eq!(page_shown(&nes), 1);
    nes.load_state(&state).unwrap();
    assert_eq!(page_shown(&nes), 2, "page restored");
    assert_eq!(nes.bus.mapper.ppu_peek(0x1010), 0x42, "CHR-RAM restored");

    // A page the latch cannot hold is refused.
    let MapperSnapshot::Cprom { chr_ram, .. } = nes.bus.mapper.snapshot() else { panic!("not CPROM") };
    assert!(nes.bus.mapper.restore(&MapperSnapshot::Cprom { page: 4, chr_ram }).is_err());

    nes.power_on();
    assert_eq!(page_shown(&nes), 0, "power-on page");
    assert!((0..0x4000).all(|o| nes.bus.mapper.chr_peek(o) == 0), "CHR-RAM cleared");
}

// ---------------------------------------------------------------------- rendering

const RED: u8 = 0x16;
const GREEN: u8 = 0x2A;
const BLUE: u8 = 0x12;
const BLACK: u8 = 0x0F;

/// A program that fills the tiles of page N with color N (bit planes `lo`, `hi` below; color 0
/// is the black backdrop) through $2007, fills the nametables with tile 0 in palette 0, turns
/// on the background from pattern table $1000, and then selects the pages in turn through the
/// table at $8000, in a loop of varying length, so that the switches land anywhere in the lines.
fn render_program() -> Vec<u8> {
    let mut a = Asm(Vec::new());
    a.init();
    a.ppu_addr(0x3F);
    for color in [BLACK, RED, GREEN, BLUE] {
        a.0.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    for (page, (lo, hi)) in [(0x00, 0x00), (0xFF, 0x00), (0x00, 0xFF), (0xFF, 0xFF)].into_iter().enumerate() {
        a.select(page as u8);
        a.fill_tiles(lo, hi);
    }
    a.fill(0x20, 0x00, 8);
    // Scroll 0, 0; background from $1000 on.
    a.0.extend([0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, 0xA9, 0x10, 0x8D, 0x00, 0x20]);
    a.0.extend([0xA9, 0x0A, 0x8D, 0x01, 0x20]);
    let main = a.here();
    // INX TXA AND #$03 TAY STA $8000,Y: the next page, through the table.
    a.0.extend([0xE8, 0x8A, 0x29, 0x03, 0xA8, 0x99, 0x00, 0x80]);
    a.0.extend([0x8A, 0x4A, 0x4A, 0x29, 0x1F, 0xA8, 0xC8]); // TXA LSR LSR AND #$1F TAY INY: wait 1-32 rounds
    let delay = a.here();
    a.0.push(0x88); // DEY
    a.branch(BNE, delay);
    let [lo, hi] = main.to_le_bytes();
    a.0.extend([0x4C, lo, hi]);
    prg(&a.0)
}

#[test]
fn mid_frame_switches_render_like_dot_by_dot() {
    let cart = cart(&render_program());
    let mut fast = Nes::new(&cart).unwrap();
    let mut dots = Nes::new(&cart).unwrap();
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switches the page without catching the PPU up
    // first would show here.
    let mut lockstep = Nes::new(&cart).unwrap();
    lockstep.bus.set_ppu_lockstep(true);
    // Filling the pages takes the first seven frames.
    for frame in 0..12 {
        fast.run_frame();
        dots.run_frame();
        lockstep.run_frame();
        // $2002 reads may leave the batched PPU behind (it catches up when that matters).
        fast.bus.sync_ppu();
        dots.bus.sync_ppu();
        assert!(fast.frame_buffer() == dots.frame_buffer(), "frame {frame}: pixels differ (dots)");
        assert!(fast.frame_buffer() == lockstep.frame_buffer(), "frame {frame}: pixels differ (lockstep)");
        assert!(fast.save_state() == dots.save_state(), "frame {frame}: state differs");
    }
    // The program wrote the pages through $2007, page by page.
    for (page, planes) in [(0, (0x00, 0x00)), (1, (0xFF, 0x00)), (2, (0x00, 0xFF)), (3, (0xFF, 0xFF))] {
        let m = &fast.bus.mapper;
        assert_eq!((m.chr_peek(page * 0x1000 + 0x7F0), m.chr_peek(page * 0x1000 + 0x7F8)), planes, "page {page}");
    }
    // Every page shows on many lines, and lines change pages midway.
    let lines: Vec<[bool; 4]> = fast
        .frame_buffer()
        .chunks(256)
        .map(|line| [BLACK, RED, GREEN, BLUE].map(|c| line.iter().any(|&p| p as u8 & 0x3F == c)))
        .collect();
    for (page, color) in ["black", "red", "green", "blue"].into_iter().enumerate() {
        assert!(lines.iter().filter(|l| l[page]).count() > 30, "page {page} ({color}) on few lines");
    }
    assert!(lines.iter().filter(|l| l.iter().filter(|&&c| c).count() > 1).count() > 30, "few split lines");
}
