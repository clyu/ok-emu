//! Mapper 97 (Irem TAM-S1): the switchable bank at $C000 and the fixed last bank at $8000,
//! the register at $8000-$BFFF only, its mirroring bit and unused bits, no bus conflicts,
//! header checks, CHR-RAM, save states, and mid-frame switches of the mirroring rendered in
//! batches like dot by dot, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::{Mapper, Nametable};

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// NES 2.0 mapper 97 image with vertical mirroring in the header (which the board ignores).
/// `chr_ram` is the header's CHR-RAM shift count (7: 8 KiB), used when `chr` is empty.
fn image_with(prg: &[u8], chr: &[u8], chr_ram: u8) -> Vec<u8> {
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let chr_ram = if chr.is_empty() { chr_ram } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, 0x11, 0x68, 0, 0, 0, chr_ram];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

/// A board with 8 KiB of CHR-RAM, like the game's.
fn cart(prg: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image_with(prg, &[], 7)).unwrap()
}

/// `banks` 16 KiB banks, each starting with its number followed by a routine `INC $0310+bank;
/// RTS` at $C001. The last bank, fixed at $8000, holds `code` at $A000. Every bank ends with
/// the vectors, as the game's do, since they show at $C000: reset to $A000, NMI and IRQ to an
/// RTI placed after `code`.
fn prg(banks: usize, code: &[u8]) -> Vec<u8> {
    let rti = 0xA000 + code.len() as u16;
    let mut prg = vec![0xEA; banks * 0x4000];
    let [lo, hi] = rti.to_le_bytes();
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        bank[..5].copy_from_slice(&[b as u8, 0xEE, 0x10 + b as u8, 0x03, 0x60]);
        bank[0x3FFA..].copy_from_slice(&[lo, hi, 0x00, 0xA0, lo, hi]);
    }
    let fixed = &mut prg[(banks - 1) * 0x4000..];
    fixed[0x2000..][..code.len()].copy_from_slice(code);
    fixed[usize::from(rti) - 0x8000] = 0x40;
    prg
}

/// Code assembled at $A000.
struct Asm(Vec<u8>);

impl Asm {
    fn here(&self) -> u16 {
        0xA000 + self.0.len() as u16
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

    /// Write `value` to the register: `LDA #value; STA $9000`.
    fn select(&mut self, value: u8) {
        self.0.extend([0xA9, value, 0x8D, 0x00, 0x90]);
    }

    /// Fill `pages` 256-byte pages of PPU memory from `$hi00` with `value`.
    fn fill(&mut self, hi: u8, value: u8, pages: u8) {
        self.0.extend([0xA9, hi, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]);
        self.0.extend([0xA9, value, 0xA2, 0x00, 0xA0, pages]); // LDA #value LDX #0 LDY #pages
        let fill = self.here();
        self.0.extend([0x8D, 0x07, 0x20, 0xE8]); // STA $2007 INX
        self.branch(BNE, fill);
        self.0.push(0x88); // DEY
        self.branch(BNE, fill);
    }
}

/// A program at $A000 that writes X to the register for each X below `banks`, storing the
/// bank marker of $8000 at $0300+X and the one of $C000 at $0330+X, and calling the bank's
/// routine (which counts at $0310+bank). It ends looping at the address it returns.
fn walk(banks: usize) -> (Vec<u8>, u16) {
    let mut a = Asm(Vec::new());
    a.init();
    a.0.extend([0xA2, 0x00]); // LDX #$00
    let step = a.here();
    a.0.extend([0x8E, 0x00, 0x90]); // STX $9000
    a.0.extend([0xAD, 0x00, 0x80, 0x9D, 0x00, 0x03]); // LDA $8000 STA $0300,X
    a.0.extend([0xAD, 0x00, 0xC0, 0x9D, 0x30, 0x03]); // LDA $C000 STA $0330,X
    a.0.extend([0x20, 0x01, 0xC0]); // JSR $C001
    a.0.extend([0xE8, 0xE0, banks as u8]); // INX CPX #banks
    a.branch(BNE, step);
    let end = a.here();
    let [lo, hi] = end.to_le_bytes();
    a.0.extend([0x4C, lo, hi]);
    (prg(banks, &a.0), end)
}

/// Write the register as a program would.
fn select(nes: &mut Nes, value: u8) {
    nes.bus.write_access(0x9000, value);
}

/// The PRG bank markers at $8000 and $C000.
fn prg_banks(nes: &Nes) -> (u8, u8) {
    (nes.bus.peek(0x8000), nes.bus.peek(0xC000))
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
    const BANKS: usize = 8;
    let (prg, end) = walk(BANKS);
    let mut nes = Nes::new(&cart(&prg)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (97, "Irem TAM-S1"));
    assert_eq!(prg_banks(&nes), (7, 0), "power-on banks");
    for _ in 0..100_000 {
        if nes.cpu.pc == end {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, end, "program did not finish");
    for b in 0..BANKS as u16 {
        assert_eq!(nes.bus.peek(0x0300 + b), 7, "$8000 stays on the last bank");
        assert_eq!(nes.bus.peek(0x0310 + b), 1, "routine in PRG bank {b}");
        assert_eq!(nes.bus.peek(0x0330 + b), b as u8, "PRG bank marker {b}");
    }
}

#[test]
fn register_selects_the_bank_and_the_mirroring() {
    // 512 KiB: all five bank bits.
    let mut nes = Nes::new(&cart(&prg(32, &[]))).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "power-on; the header's is ignored");
    assert_eq!(nametables(&nes.bus.mapper), [0, 0, 1, 1]);
    select(&mut nes, 0x80);
    assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((31, 0), Mirroring::Vertical));
    assert_eq!(nametables(&nes.bus.mapper), [0, 1, 0, 1]);
    select(&mut nes, 0x9F);
    assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((31, 31), Mirroring::Vertical));
    // Bits 5 and 6 do nothing.
    select(&mut nes, 0x75);
    assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((31, 21), Mirroring::Horizontal));
    assert_eq!(nametables(&nes.bus.mapper), [0, 0, 1, 1]);
    // The register answers anywhere in $8000-$BFFF, and nowhere else.
    for addr in [0x8000, 0xBFFF] {
        select(&mut nes, 0x00);
        nes.bus.write_access(addr, 0x83);
        assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((31, 3), Mirroring::Vertical), "${addr:04X}");
    }
    for addr in [0xC000, 0xE000, 0xFFFF, 0x7FFF, 0x6000, 0x5000] {
        nes.bus.write_access(addr, 0x0C);
        assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((31, 3), Mirroring::Vertical), "${addr:04X}");
    }

    // The game's values: $40-$4F horizontal, $80-$8F vertical, on its 256 KiB.
    let mut game = Nes::new(&cart(&prg(16, &[]))).unwrap();
    for bank in 0..16u8 {
        select(&mut game, 0x40 | bank);
        assert_eq!((prg_banks(&game), game.bus.mapper.mirroring()), ((15, bank), Mirroring::Horizontal));
        select(&mut game, 0x80 | bank);
        assert_eq!((prg_banks(&game), game.bus.mapper.mirroring()), ((15, bank), Mirroring::Vertical));
    }

    // 64 KiB keeps two bank bits.
    let mut small = Nes::new(&cart(&prg(4, &[]))).unwrap();
    assert_eq!(prg_banks(&small), (3, 0));
    select(&mut small, 0x1E);
    assert_eq!(prg_banks(&small), (3, 2));
}

#[test]
fn no_bus_conflicts() {
    let mut nes = Nes::new(&cart(&prg(4, &[]))).unwrap();
    // $8000 holds 3, the fixed bank's marker: ANDed with it, $82 would latch 2, horizontal.
    nes.bus.write_access(0x8000, 0x82);
    assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((3, 2), Mirroring::Vertical));
    // $9000 holds $EA: ANDed with it, $81 would latch $80, bank 0.
    nes.bus.write_access(0x9000, 0x81);
    assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((3, 1), Mirroring::Vertical));
}

#[test]
fn a_16_kib_image_shows_at_both_windows() {
    let mut nes = Nes::new(&cart(&prg(1, &[]))).unwrap();
    assert_eq!(prg_banks(&nes), (0, 0));
    select(&mut nes, 0x85);
    assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((0, 0), Mirroring::Vertical));
}

#[test]
fn unsupported_headers_are_rejected() {
    // PRG-ROM: powers of two from 16 to 512 KiB.
    for units in [1usize, 2, 4, 8, 16, 32] {
        assert!(Mapper::new(&cart(&vec![0; units * 0x4000])).is_ok(), "{} KiB", units * 16);
    }
    for units in [3usize, 6, 64] {
        let err = Mapper::new(&cart(&vec![0; units * 0x4000])).unwrap_err();
        assert!(err.to_string().contains("mapper 97 PRG-ROM"), "{} KiB: {err}", units * 16);
    }
    // CHR: 8 KiB, RAM or ROM; the board has no CHR banking.
    let p = prg(2, &[]);
    assert!(Mapper::new(&Cartridge::from_bytes(&image_with(&p, &[0x55; 0x2000], 0)).unwrap()).is_ok());
    for (chr, ram, what) in [(vec![0x55; 0x4000], 0, "16 KiB of CHR-ROM"), (vec![], 8, "16 KiB of CHR-RAM")] {
        let err = Mapper::new(&Cartridge::from_bytes(&image_with(&p, &chr, ram)).unwrap()).unwrap_err();
        assert!(err.to_string().contains("mapper 97 CHR"), "{what}: {err}");
    }
}

#[test]
fn chr_ram_and_save_states() {
    let mut nes = Nes::new(&cart(&prg(4, &[]))).unwrap();
    assert_eq!(nes.bus.mapper.chr_len(), 0x2000);
    nes.bus.mapper.ppu_write(0x0010, 0x42);
    nes.bus.mapper.ppu_write(0x1FFF, 0x24);
    assert_eq!((nes.bus.mapper.chr_peek(0x0010), nes.bus.mapper.chr_peek(0x1FFF)), (0x42, 0x24));
    select(&mut nes, 0x82);
    let state = nes.save_state();
    select(&mut nes, 0x01);
    nes.bus.mapper.ppu_write(0x0010, 0xEE);
    assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((3, 1), Mirroring::Horizontal));
    nes.load_state(&state).unwrap();
    assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((3, 2), Mirroring::Vertical));
    assert_eq!(nes.bus.read_access(0xC000), 2, "PRG mapping restored");
    assert_eq!(nes.bus.mapper.ppu_peek(0x0010), 0x42, "CHR-RAM restored");
    nes.power_on();
    assert_eq!((prg_banks(&nes), nes.bus.mapper.mirroring()), ((3, 0), Mirroring::Horizontal));
    assert_eq!(nes.bus.mapper.ppu_peek(0x0010), 0, "CHR-RAM cleared");
}

// ---------------------------------------------------------------------- rendering

const RED: u16 = 0x16;
const GREEN: u16 = 0x2A;

/// A program that fills the background pattern table with $FF (every tile in color 3), CIRAM
/// page 0 with tile $00 in palette 0 (red) and page 1 with tile $FF in palette 3 (green),
/// scrolls by half a screen so that the left half shows nametable $2000 and the right half
/// $2400, turns the background on, and then writes the register in a loop of varying length,
/// so that the switches of the mirroring land anywhere in the lines, and PRG switches change
/// the routine it calls (which counts at $0310+bank).
fn render_program() -> Vec<u8> {
    let mut a = Asm(Vec::new());
    a.init();
    // 32 bytes from $BC00 to the palettes.
    a.0.extend([0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, 0xA2, 0x00]);
    let copy = a.here();
    a.0.extend([0xBD, 0x00, 0xBC, 0x8D, 0x07, 0x20, 0xE8, 0xE0, 0x20]); // LDA $BC00,X STA $2007 INX CPX #32
    a.branch(BNE, copy);
    a.fill(0x00, 0xFF, 0x10);
    // Vertical mirroring shows page 1 at $2400, horizontal page 0.
    a.select(0x80);
    a.fill(0x24, 0xFF, 4);
    a.select(0x00);
    a.fill(0x20, 0x00, 4);
    // Scroll 128, 0 from nametable $2000, background on.
    a.0.extend([0xA9, 0x80, 0x8D, 0x05, 0x20, 0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20]);
    a.0.extend([0xA9, 0x0A, 0x8D, 0x01, 0x20]);
    let main = a.here();
    // INX TXA AND #$1F TAY LDA $BD00,Y STA $9000: the next value from the sequence table.
    a.0.extend([0xE8, 0x8A, 0x29, 0x1F, 0xA8, 0xB9, 0x00, 0xBD, 0x8D, 0x00, 0x90]);
    a.0.extend([0x20, 0x01, 0xC0]); // JSR $C001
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
    // Register values: the PRG bank goes round 0-3 with each write, the mirroring changes
    // every other write (so some writes keep it), and the unused bits 5-6 vary.
    for i in 0..32u8 {
        fixed[0x3D00 + usize::from(i)] = (i >> 1 & 1) << 7 | (i >> 2 & 3) << 5 | (i & 3);
    }
    prg
}

#[test]
fn mid_frame_switches_render_like_dot_by_dot() {
    let cart = cart(&render_program());
    let mut fast = Nes::new(&cart).unwrap();
    let mut dots = Nes::new(&cart).unwrap();
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switches the mirroring without catching the PPU up
    // first would show here.
    let mut lockstep = Nes::new(&cart).unwrap();
    lockstep.bus.set_ppu_lockstep(true);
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
    }
    for b in 0..4 {
        assert!(fast.bus.peek(0x0310 + b) != 0, "the loop ran in bank {b}");
    }
    // Lines in page 0 only (horizontal) and lines showing page 1 (vertical).
    let lines: Vec<(bool, bool)> = fast
        .frame_buffer()
        .chunks(256)
        .map(|line| (line.iter().any(|&p| p & 0x3F == RED), line.iter().any(|&p| p & 0x3F == GREEN)))
        .collect();
    assert!(lines.iter().any(|&(red, green)| red && !green), "no horizontal line");
    assert!(lines.iter().filter(|&&(_, green)| green).count() > 50, "few vertical lines");
}
