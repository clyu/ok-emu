//! Mapper 185 (CNROM with the CHR-ROM's chip selects on the latch): the latch values that
//! enable the CHR-ROM on each submapper, open bus while it is off, the reads of $2007 that turn
//! it on without a submapper, bus conflicts, save states, refused images, and chip-select
//! writes and $2007 reads while the PPU renders, with a lazily run PPU.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::Cartridge;
use okfc_core::mapper::{Mapper, MapperError, MapperSnapshot};

/// CHR-ROM byte at `offset`: never the low byte of the offset, which reads return while the
/// ROM is off.
fn chr_byte(offset: usize) -> u8 {
    offset as u8 ^ 0xA5 ^ (offset >> 8) as u8
}

/// NES 2.0 mapper 185 image with vertical mirroring, 32 KiB of PRG-ROM and 8 KiB of CHR-ROM.
/// `program` starts at $8000 and is the reset target; $FF00 holds a table (`table[n] = n`, so
/// latch writes are free of bus conflicts) and $FFF0 an RTI for NMI and IRQ.
fn image(submapper: u8, program: &[u8]) -> Vec<u8> {
    let mut img = vec![b'N', b'E', b'S', 0x1A, 2, 1, 0x91, 0xB8, submapper << 4, 0, 0, 0, 0, 0, 0, 0];
    let mut prg = vec![0xEA; 0x8000];
    prg[..program.len()].copy_from_slice(program);
    for n in 0..0xF0u8 {
        prg[0x7F00 + usize::from(n)] = n;
    }
    prg[0x7FF0] = 0x40; // $FFF0 RTI
    prg[0x7FFA..].copy_from_slice(&[0xF0, 0xFF, 0x00, 0x80, 0xF0, 0xFF]);
    img.extend(prg);
    img.extend((0..0x2000).map(chr_byte));
    img
}

fn cart(submapper: u8, program: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(submapper, program)).unwrap()
}

/// Does the CHR-ROM answer pattern reads? Checks a byte in each pattern table, and that they
/// read the low byte of their address otherwise.
fn chr_on(nes: &Nes) -> bool {
    let addrs = [0x0123u16, 0x1FF0];
    let reads = addrs.map(|a| nes.bus.mapper.ppu_peek(a));
    if reads == addrs.map(|a| chr_byte(usize::from(a))) {
        return true;
    }
    assert_eq!(reads, [0x23, 0xF0], "open bus is the low byte of the address");
    false
}

#[test]
fn each_submapper_enables_one_chip_select_value() {
    for sub in 4..=7u8 {
        let mut nes = Nes::new(&cart(sub, &[])).unwrap();
        assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (185, "CNROM (CHR enable)"));
        assert_eq!(chr_on(&nes), sub == 4, "submapper {sub} at power-on (latch 0)");
        // Bits 0-1 decide; the others (bits 4 and 5 drive the security diodes) do not.
        for value in 0..0xF0u8 {
            nes.bus.write_access(0xFF00 + u16::from(value), value);
            assert_eq!(chr_on(&nes), value & 3 == sub - 4, "submapper {sub}, latch {value:#04x}");
        }
        // Writes below $8000 do not reach the latch.
        nes.bus.write_access(0xFF00 + u16::from(sub - 4), sub - 4);
        nes.bus.write_access(0x5000, sub - 3);
        nes.bus.write_access(0x7000, sub - 3);
        assert!(chr_on(&nes), "submapper {sub}: writes below $8000");
    }
}

#[test]
fn latch_writes_have_bus_conflicts() {
    let mut nes = Nes::new(&cart(7, &[])).unwrap();
    // $FF03 holds 3, $FF01 holds 1 and $FF00 holds 0: the latch gets the value ANDed with them.
    nes.bus.write_access(0xFF03, 0xFF);
    assert!(chr_on(&nes));
    nes.bus.write_access(0xFF01, 0xFF);
    assert!(!chr_on(&nes), "$FF & $01");
    nes.bus.write_access(0xFF03, 0x03);
    nes.bus.write_access(0xFF00, 0x03);
    assert!(!chr_on(&nes), "$03 & $00");
}

/// The games' check: latch a wrong value, read PPU $1F20 through $2007 into $0300, latch the
/// right one and read it again into $0301.
#[rustfmt::skip]
fn check_program(wrong: u8, right: u8) -> Vec<u8> {
    vec![
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 8000 BIT $2002 / BPL $8000
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 8005 BIT $2002 / BPL $8005
        0xA2, 0x00,                   // 800A LDX #$00
        0xAD, wrong, 0xFF,            // 800C LDA $FFxx
        0x8D, wrong, 0xFF,            // 800F STA $FFxx    ; wrong chip select
        0x20, 0x22, 0x80,             // 8012 JSR $8022
        0xAD, right, 0xFF,            // 8015 LDA $FFxx
        0x8D, right, 0xFF,            // 8018 STA $FFxx    ; right chip select
        0x20, 0x22, 0x80,             // 801B JSR $8022
        0x4C, 0x1E, 0x80,             // 801E JMP $801E
        0xEA,                         // 8021
        0xA9, 0x1F, 0x8D, 0x06, 0x20, // 8022 LDA #$1F / STA $2006
        0xA9, 0x20, 0x8D, 0x06, 0x20, // 8027 LDA #$20 / STA $2006
        0xAD, 0x07, 0x20,             // 802C LDA $2007    ; fills the read buffer
        0xAD, 0x07, 0x20,             // 802F LDA $2007
        0x9D, 0x00, 0x03,             // 8032 STA $0300,X
        0xE8,                         // 8035 INX
        0x60,                         // 8036 RTS
    ]
}

fn run_to(nes: &mut Nes, pc: u16) {
    for _ in 0..100_000 {
        if nes.cpu.pc == pc {
            return;
        }
        nes.step();
    }
    panic!("program did not reach ${pc:04X}");
}

#[test]
fn the_games_check_reads_open_bus_then_chr() {
    // Submapper 5 latches $13 and then $21, as Spy vs Spy does. Without a submapper, the first
    // two reads of $2007 see no CHR-ROM, whatever the latch holds, and the later ones do, also
    // after the reset button.
    let expected = [0x20, chr_byte(0x1F20)];
    for sub in [5, 0] {
        let mut nes = Nes::new(&cart(sub, &check_program(0x13, 0x21))).unwrap();
        run_to(&mut nes, 0x801E);
        assert_eq!([nes.bus.peek(0x0300), nes.bus.peek(0x0301)], expected, "submapper {sub}");
        nes.bus.write_access(0x0300, 0);
        nes.bus.write_access(0x0301, 0);
        nes.reset();
        run_to(&mut nes, 0x801E);
        assert_eq!([nes.bus.peek(0x0300), nes.bus.peek(0x0301)], expected, "submapper {sub} after reset");
    }
}

#[test]
fn without_a_submapper_the_third_read_of_ppudata_turns_chr_on() {
    let mut nes = Nes::new(&cart(0, &[])).unwrap();
    for value in 0..4 {
        nes.bus.write_access(0xFF00 + value, value as u8);
        assert!(!chr_on(&nes), "latch {value} before the reads");
    }
    nes.bus.read_access(0x2007);
    assert!(!chr_on(&nes), "after one read");
    let state = nes.save_state();
    nes.bus.read_access(0x2007);
    assert!(chr_on(&nes), "after two reads");
    for value in 0..4 {
        nes.bus.write_access(0xFF00 + value, value as u8);
        assert!(chr_on(&nes), "latch {value} after the reads");
    }
    nes.load_state(&state).unwrap();
    assert!(!chr_on(&nes), "state saved after one read");
    nes.bus.read_access(0x2007);
    assert!(chr_on(&nes), "one more read after loading it");
    nes.reset();
    assert!(!chr_on(&nes), "after the reset button");
    nes.bus.read_access(0x2007);
    nes.bus.read_access(0x2007);
    assert!(chr_on(&nes));
    nes.power_on();
    assert!(!chr_on(&nes), "after power-on");
}

#[test]
fn save_state_restores_the_chip_select() {
    let mut nes = Nes::new(&cart(6, &[])).unwrap();
    nes.bus.write_access(0xFF22, 0x22);
    let state = nes.save_state();
    nes.bus.write_access(0xFF20, 0x20);
    assert!(!chr_on(&nes));
    nes.load_state(&state).unwrap();
    assert!(chr_on(&nes));
    nes.power_on();
    assert!(!chr_on(&nes), "power-on latch 0");

    // States of other boards and impossible ones are refused.
    let m = &mut nes.bus.mapper;
    assert!(m.restore(&MapperSnapshot::Cnrom { bank: 0, chr_ram: None }).is_err(), "mapper 3 state");
    assert!(m.restore(&MapperSnapshot::Cnrom185 { chip_select: 4, masked_reads: 0 }).is_err(), "chip select 4");
    assert!(m.restore(&MapperSnapshot::Cnrom185 { chip_select: 2, masked_reads: 1 }).is_err(), "masked reads");
    let mut cnrom = Mapper::new(
        &Cartridge::from_bytes(&{
            let mut img = image(0, &[]);
            img[6] = 0x31; // mapper 3
            img[7] = 0x08;
            img
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(cnrom.number(), 3);
    assert!(cnrom.restore(&MapperSnapshot::Cnrom185 { chip_select: 0, masked_reads: 0 }).is_err(), "on mapper 3");
}

#[test]
fn images_the_board_cannot_have_are_refused() {
    let refused = |img: Vec<u8>, what: &str| match Mapper::new(&Cartridge::from_bytes(&img).unwrap()) {
        Err(MapperError::Invalid(_)) => {}
        other => panic!("{what}: {other:?}"),
    };
    for sub in [1, 2, 3, 8, 15] {
        refused(image(sub, &[]), &format!("submapper {sub}"));
    }
    let mut img = image(5, &[]);
    img[5] = 2;
    img.extend((0x2000..0x4000).map(chr_byte));
    refused(img, "16 KiB of CHR-ROM");
    let mut img = image(5, &[]);
    img[5] = 0;
    img[11] = 0x07;
    img.truncate(16 + 0x8000);
    refused(img, "CHR-RAM");
}

// ---------------------------------------------------------------------- lazy PPU

/// Everything the program can observe, plus the picture.
fn observable(nes: &Nes) -> (Vec<u8>, Vec<u8>, Vec<u16>, String, u64) {
    let c = &nes.cpu;
    let regs = vec![c.a, c.x, c.y, c.s, c.p, c.pc as u8, (c.pc >> 8) as u8];
    let ram = nes.bus.arena.region_dump(Region::Ram);
    (regs, ram, nes.frame_buffer().to_vec(), format!("{:?}", nes.bus.mapper.snapshot()), nes.cycles())
}

/// Sets the palette, fills the nametables and turns rendering on at the start of vblank.
#[rustfmt::skip]
fn rendering_setup() -> Vec<u8> {
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x12, 0x0F, 0x27, 0x19, 0x30] {
        code.extend_from_slice(&[0xA9, color, 0x8D, 0x07, 0x20]);
    }
    code.extend_from_slice(&[
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA0, 0x04, 0xA2, 0x00,       // LDY #4 LDX #0
        0x8A, 0x8D, 0x07, 0x20,       // TXA STA $2007   ; tiles and attributes
        0xE8, 0xD0, 0xF9,             // INX BNE *-7
        0x88, 0xD0, 0xF6,             // DEY BNE *-10
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x1E, 0x8D, 0x01, 0x20, // background and sprites on
    ]);
    code
}

/// Runs `code` with a lazily run PPU and with one caught up at every dot, frame by frame, and
/// returns the pictures after checking that they and everything else agree.
fn lazy_and_lockstep_agree(cart: &Cartridge, frames: usize) -> Vec<Vec<u16>> {
    let mut fast = Nes::new(cart).unwrap();
    let mut slow = Nes::new(cart).unwrap();
    slow.bus.set_ppu_lockstep(true);
    let mut pictures = Vec::new();
    for frame in 0..frames {
        fast.run_frame();
        slow.run_frame();
        let (a, b) = (observable(&fast), observable(&slow));
        assert!(a.4 == b.4 && a.0 == b.0, "frame {frame}: CPU differs");
        assert!(a.1 == b.1, "frame {frame}: RAM differs");
        assert!(a.3 == b.3, "frame {frame}: mapper differs\n{}\n{}", a.3, b.3);
        assert!(a.2 == b.2, "frame {frame}: pixels differ");
        pictures.push(a.2);
    }
    pictures
}

/// With rendering on, the main loop writes the next chip-select value every 20 CPU cycles, at
/// a different dot of every scanline, so the CHR-ROM goes on and off within lines.
#[test]
fn mid_frame_chip_select_writes_match_a_lockstep_ppu() {
    let mut code = rendering_setup();
    let main = 0x8000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0x8A, 0x29, 0x03, 0xA8,       // TXA AND #3 TAY
        0xB9, 0x00, 0xFF,             // LDA $FF00,Y
        0x99, 0x00, 0xFF,             // STA $FF00,Y     ; chip select Y
        0xE8,                         // INX
        0x4C, main as u8, (main >> 8) as u8, // JMP main
    ]);
    for sub in 4..=7 {
        lazy_and_lockstep_agree(&cart(sub, &code), 8);
    }
}

/// Without a submapper, two reads of $2007 in the middle of a rendered frame turn the CHR-ROM
/// on from there.
#[test]
fn mid_frame_ppudata_reads_match_a_lockstep_ppu() {
    let mut code = rendering_setup();
    let end = 0x8000 + code.len() as u16 + 18;
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0xA2, 0x05,                   // LDX #5
        0x88, 0xD0, 0xFD,             // DEY BNE *-1     ; about 6400 cycles, into the picture
        0xCA, 0xD0, 0xFA,             // DEX BNE *-4
        0xAD, 0x07, 0x20,             // LDA $2007
        0x88, 0xD0, 0xFD,             // DEY BNE *-1     ; about 11 lines
        0xAD, 0x07, 0x20,             // LDA $2007
        0x4C, end as u8, (end >> 8) as u8, // JMP *
    ]);
    let pictures = lazy_and_lockstep_agree(&cart(0, &code), 6);
    let last = pictures.last().unwrap();
    assert!(pictures.iter().any(|p| p != last), "the CHR-ROM coming on does not show");
}
