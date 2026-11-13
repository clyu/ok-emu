//! Mapper 77 (Irem LROG017): PRG and CHR-ROM bank switching under running code, bus
//! conflicts, the CHR-RAM beside the switchable CHR-ROM, the four nametables and the open bus
//! at PPU $3000-$3FFF, header checks, save states, and mid-frame bank switches rendered in
//! batches like dot by dot, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::{Mapper, Nametable};

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// NES 2.0 mapper 77 image with the four-screen bit and 8 KiB of CHR-RAM, as Napoleon Senki's
/// header gives them.
fn image(prg: &[u8], chr: &[u8]) -> Vec<u8> {
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, 0xD8, 0x48, 0, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

fn cart(prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(prg, chr)).unwrap()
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

/// `banks` 2 KiB CHR-ROM banks, each holding its number at $0000, `$80 | bank` at $07FF and a
/// pattern of its own elsewhere.
fn chr(banks: usize) -> Vec<u8> {
    (0..banks * 0x800)
        .map(|i| {
            let bank = (i / 0x800) as u8;
            match i % 0x800 {
                0 => bank,
                0x7FF => 0x80 | bank,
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

    /// `$2006 = addr`.
    fn ppu_addr(&mut self, addr: u16) {
        let [lo, hi] = addr.to_le_bytes();
        self.0.extend([0xA9, hi, 0x8D, 0x06, 0x20, 0xA9, lo, 0x8D, 0x06, 0x20]);
    }
}

/// A program at $E000 that selects PRG and CHR bank X together for each X below `banks`,
/// writing the latch at $FF00 + X * $11 (the value read from the table), storing the bank
/// marker of $8000 at $0300+X, calling the bank's routine (which counts at $0310+bank) and
/// storing CHR $0000, read through $2007, at $0320+X. It ends looping at the address it
/// returns.
fn walk(banks: usize) -> (Vec<u8>, u16) {
    let mut a = Asm(Vec::new());
    a.init();
    a.0.extend([0xA2, 0x00]); // LDX #$00
    let step = a.here();
    a.0.extend([0x8A, 0x0A, 0x0A, 0x0A, 0x0A]); // TXA ASL ASL ASL ASL
    a.0.extend([0x86, 0x00, 0x05, 0x00, 0xA8]); // STX $00 ORA $00 TAY: latch X * $11
    a.0.extend([0xB9, 0x00, 0xFF, 0x99, 0x00, 0xFF]); // LDA $FF00,Y STA $FF00,Y
    a.0.extend([0xAD, 0x00, 0x80, 0x9D, 0x00, 0x03]); // LDA $8000 STA $0300,X
    a.0.extend([0x20, 0x01, 0x80]); // JSR $8001
    a.ppu_addr(0x0000);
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

/// The CHR-ROM bank marker at PPU $0000 (checked against $07FF).
fn chr_bank(nes: &Nes) -> u8 {
    let bank = nes.bus.mapper.ppu_peek(0x0000);
    assert_eq!(nes.bus.mapper.ppu_peek(0x07FF), 0x80 | bank, "whole 2 KiB window switched");
    bank
}

/// `$2006 = addr`, then `$2007 = value`.
fn ppu_write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(0x2006, (addr >> 8) as u8);
    nes.bus.write_access(0x2006, addr as u8);
    nes.bus.write_access(0x2007, value);
}

/// What the CPU reads through $2007 at `addr`: the buffer that a read there fills, returned
/// by the next read below the palette.
fn ppu_read(nes: &mut Nes, addr: u16) -> u8 {
    nes.bus.write_access(0x2006, (addr >> 8) as u8);
    nes.bus.write_access(0x2006, addr as u8);
    nes.bus.read_access(0x2007);
    nes.bus.write_access(0x2006, 0x20);
    nes.bus.write_access(0x2006, 0x00);
    nes.bus.read_access(0x2007)
}

#[test]
fn program_switches_banks_and_reads_them() {
    const BANKS: usize = 4;
    let (prg, end) = walk(BANKS);
    let mut nes = Nes::new(&cart(&prg, &chr(16))).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (77, "Irem LROG017"));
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
fn latch_selects_prg_and_chr_rom_banks() {
    // Napoleon Senki's sizes: 128 KiB of PRG-ROM and 32 KiB of CHR-ROM.
    let mut nes = Nes::new(&cart(&prg(4, &[]), &chr(16))).unwrap();
    select(&mut nes, 0x52);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (2, 5));
    select(&mut nes, 0xF3);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (3, 15));
    // Bits 2-3 wrap at four PRG banks.
    select(&mut nes, 0x1E);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (2, 1));
    // Writes below $8000 do nothing.
    nes.bus.write_access(0x6000, 0x33);
    nes.bus.write_access(0x5000, 0x33);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (2, 1));

    // 512 KiB of PRG-ROM use all four PRG bits; 8 KiB of CHR-ROM two CHR bits.
    let mut big = Nes::new(&cart(&prg(16, &[]), &chr(4))).unwrap();
    select(&mut big, 0x7B);
    assert_eq!((prg_bank(&big), chr_bank(&big)), (11, 3));
    select(&mut big, 0x46);
    assert_eq!((prg_bank(&big), chr_bank(&big)), (6, 0));
}

#[test]
fn bus_conflicts_and_the_latch() {
    let mut nes = Nes::new(&cart(&prg(4, &[]), &chr(16))).unwrap();
    // $FF12 holds $12: writing $33 there latches $33 & $12.
    nes.bus.write_access(0xFF12, 0x33);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (2, 1));
    // The ROM byte of the bank being switched away from counts.
    nes.bus.write_access(0x8000, 0xFF);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (2, 0), "PRG bank 2 starts with its number");
    nes.bus.write_access(0xFF31, 0xFF);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (1, 3));
}

#[test]
fn chr_ram_sits_beside_the_chr_rom_bank() {
    let mut nes = Nes::new(&cart(&prg(4, &[]), &chr(16))).unwrap();
    let m = &mut nes.bus.mapper;
    assert_eq!(m.chr_len(), 0x8000 + 0x1800, "the CHR-ROM, then 6 KiB of CHR-RAM");
    // $0000-$07FF is the CHR-ROM: writes are lost.
    m.ppu_write(0x0010, 0xEE);
    assert_eq!(m.chr_peek(0x0010), chr(1)[0x10]);
    // $0800-$1FFF is the CHR-RAM, whatever the CHR bank.
    for (addr, value) in [(0x0800, 0x11), (0x1234, 0x22), (0x1FFF, 0x33)] {
        m.ppu_write(addr, value);
        assert_eq!(m.chr_peek(0x8000 + usize::from(addr) - 0x800), value, "PPU ${addr:04X}");
    }
    select(&mut nes, 0x70);
    assert_eq!(chr_bank(&nes), 7);
    let m = &nes.bus.mapper;
    assert_eq!((m.ppu_peek(0x0800), m.ppu_peek(0x1234), m.ppu_peek(0x1FFF)), (0x11, 0x22, 0x33));
    // The view the batched renderer reads agrees.
    let view = m.chr_view();
    for addr in (0..0x2000).step_by(0x3F) {
        assert_eq!(view.read(addr), m.ppu_peek(addr), "PPU ${addr:04X}");
    }
    // The CPU reaches it through $2007.
    ppu_write(&mut nes, 0x1800, 0x44);
    assert_eq!(nes.bus.mapper.ppu_peek(0x1800), 0x44);
    assert_eq!(ppu_read(&mut nes, 0x1800), 0x44);
    // Power-on clears it.
    nes.power_on();
    assert_eq!((nes.bus.mapper.ppu_peek(0x0800), nes.bus.mapper.ppu_peek(0x1800)), (0, 0));
}

#[test]
fn four_nametables_and_nothing_from_3000() {
    // An iNES 1.0 header with vertical mirroring: the board has four nametables anyway.
    let mut img = image(&prg(4, &[]), &chr(16));
    (img[6], img[7], img[11]) = (0xD1, 0x40, 0);
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::FourScreen);
    assert_eq!(nes.bus.mapper.chr_len(), 0x8000 + 0x1800, "CHR-RAM without the header's");
    let tables: Vec<Nametable> = (0..8).map(|i| nes.bus.mapper.nametable((0x2000 + 0x400 * i) >> 10)).collect();
    assert_eq!(&tables[..4], [0, 1, 2, 3].map(Nametable::Ciram));
    assert_eq!(&tables[4..], [Nametable::Board; 4], "$3000-$3FFF");

    for (i, addr) in [0x2000, 0x2400, 0x2800, 0x2C00].into_iter().enumerate() {
        ppu_write(&mut nes, addr + 0x123, 0x10 + i as u8);
    }
    for (i, addr) in [0x2000, 0x2400, 0x2800, 0x2C00].into_iter().enumerate() {
        assert_eq!(ppu_read(&mut nes, addr + 0x123), 0x10 + i as u8, "${addr:04X}");
    }
    // Nothing answers at $3000-$3EFF: writes are lost, and reads find the low byte of the
    // address left on the bus.
    ppu_write(&mut nes, 0x3123, 0x55);
    assert_eq!(ppu_read(&mut nes, 0x2123), 0x10);
    assert_eq!(ppu_read(&mut nes, 0x3123), 0x23);
    assert_eq!(ppu_read(&mut nes, 0x3EC5), 0xC5);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x3A9B), 0x9B);
    // A palette read fills the buffer from the bus at $3Fxx too.
    assert_eq!(ppu_read(&mut nes, 0x3F17), 0x17);
}

#[test]
fn no_prg_ram_whatever_the_header_says() {
    // An iNES 1.0 header with the battery bit: such headers give 8 KiB of PRG-RAM.
    let mut img = image(&prg(4, &[]), &chr(16));
    (img[6], img[7]) = (0xDA, 0x40);
    let cart = Cartridge::from_bytes(&img).unwrap();
    assert_eq!(cart.header.total_prg_ram(), 0x2000);
    let mut nes = Nes::new(&cart).unwrap();
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
    assert!(nes.battery_ram().is_empty(), "nothing for the battery to keep");
    for addr in [0x6000, 0x7FFF] {
        nes.bus.write_access(addr, 0x12);
        nes.bus.open_bus = 0x60;
        assert_eq!(nes.bus.read_access(addr), 0x60, "${addr:04X}");
    }
}

#[test]
fn unsupported_headers_are_rejected() {
    // PRG-ROM: powers of two from 32 to 512 KiB.
    for units in [2usize, 4, 8, 16, 32] {
        assert!(Mapper::new(&cart(&vec![0; units * 0x4000], &chr(16))).is_ok(), "{} KiB", units * 16);
    }
    for units in [1usize, 3, 6, 64] {
        let err = Mapper::new(&cart(&vec![0; units * 0x4000], &chr(16))).unwrap_err();
        assert!(err.to_string().contains("mapper 77 PRG-ROM"), "{} KiB: {err}", units * 16);
    }
    // CHR-ROM: powers of two up to 32 KiB; the board has no CHR without it.
    for banks in [0usize, 12, 32] {
        let err = Mapper::new(&cart(&prg(4, &[]), &chr(banks))).unwrap_err();
        assert!(err.to_string().contains("mapper 77 CHR-ROM"), "{} KiB: {err}", banks * 2);
    }
}

#[test]
fn save_state_restores_banks_and_chr_ram() {
    let mut nes = Nes::new(&cart(&prg(4, &[]), &chr(16))).unwrap();
    select(&mut nes, 0xA3);
    nes.bus.mapper.ppu_write(0x0C00, 0x5A);
    let state = nes.save_state();
    select(&mut nes, 0x12);
    nes.bus.mapper.ppu_write(0x0C00, 0x00);
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (2, 1));
    nes.load_state(&state).unwrap();
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (3, 10));
    assert_eq!(nes.bus.mapper.ppu_peek(0x0C00), 0x5A, "CHR-RAM restored");
    assert_eq!(nes.bus.read_access(0x8001), 0xEE, "PRG mapping restored");
    nes.power_on();
    assert_eq!((prg_bank(&nes), chr_bank(&nes)), (0, 0));
}

// ---------------------------------------------------------------------- rendering

/// A program that fills the CHR-RAM and the four nametables (each with tiles 0-255 in an order
/// of its own), places sprites from the CHR-RAM at $1000, scrolls to the middle of the four
/// nametables, turns the background and sprites on, and then writes the latch in a loop, so
/// that CHR-ROM switches land anywhere in the lines and PRG switches replace the loop's code
/// (the same in every bank) under it. The loop calls each bank's routine, which counts at
/// $0310+bank.
fn render_program() -> Vec<u8> {
    let mut a = Asm(Vec::new());
    a.init();
    a.ppu_addr(0x3F00);
    for color in [0x0F, 0x16, 0x2A, 0x12, 0x0F, 0x27, 0x19, 0x30] {
        a.0.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    a.ppu_addr(0x3F11);
    for color in [0x30, 0x21, 0x06] {
        a.0.extend([0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // Pages $08-$1F of the CHR-RAM and $20-$2F of the nametables: byte X of page Y holds X ^ Y.
    for (start, pages) in [(0x0800, 0x18), (0x2000, 0x10)] {
        a.ppu_addr(start);
        a.0.extend([0xA0, pages]); // LDY #pages
        let outer = a.here();
        a.0.extend([0x84, 0x00, 0xA2, 0x00]); // STY $00 LDX #0
        let inner = a.here();
        a.0.extend([0x8A, 0x45, 0x00, 0x8D, 0x07, 0x20, 0xE8]); // TXA EOR $00 STA $2007 INX
        a.branch(BNE, inner);
        a.0.push(0x88); // DEY
        a.branch(BNE, outer);
    }
    // 16 sprites with tiles $00-$0F of $1000.
    a.0.extend([0xA9, 0x00, 0x8D, 0x03, 0x20]);
    for i in 0..16u8 {
        for byte in [20 + i * 12, i, i & 3, 30 + i * 13] {
            a.0.extend([0xA9, byte, 0x8D, 0x04, 0x20]);
        }
    }
    a.0.extend([0xA9, 0x08, 0x8D, 0x00, 0x20]); // sprites at $1000, nametable $2000
    a.0.extend([0xA9, 0x80, 0x8D, 0x05, 0x20, 0xA9, 0x78, 0x8D, 0x05, 0x20]); // scroll 128, 120
    a.0.extend([0xA9, 0x1E, 0x8D, 0x01, 0x20]); // background and sprites on
    let main = a.here();
    a.0.extend([0xE8, 0x8A, 0x29, 0xF3, 0xA8]); // INX TXA AND #$F3 TAY
    a.0.extend([0xB9, 0x00, 0xFF, 0x99, 0x00, 0xFF]); // LDA $FF00,Y STA $FF00,Y
    a.0.extend([0x20, 0x01, 0x80]); // JSR $8001
    let [lo, hi] = main.to_le_bytes();
    a.0.extend([0x4C, lo, hi]);
    prg(4, &a.0)
}

#[test]
fn mid_frame_bank_switches_render_like_dot_by_dot() {
    let cart = cart(&render_program(), &chr(16));
    let mut fast = Nes::new(&cart).unwrap();
    let mut dots = Nes::new(&cart).unwrap();
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switches the CHR bank without catching the PPU up
    // first would show here.
    let mut lockstep = Nes::new(&cart).unwrap();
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
    // The picture shows the four nametables, the CHR-ROM and the CHR-RAM: many colours.
    let mut colors: Vec<_> = fast.frame_buffer().to_vec();
    colors.sort_unstable();
    colors.dedup();
    assert!(colors.len() >= 4, "{} colours", colors.len());
}
