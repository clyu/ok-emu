//! Mappers 93 and 89 (Sunsoft-2 on the Sunsoft-3R and Sunsoft-3 boards): bank switching, bus
//! conflicts, the CHR-RAM enable of mapper 93, the CHR-ROM bank and one-screen mirroring of
//! mapper 89, smaller and refused images, save states, and mid-frame register writes with a
//! lazily run PPU.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::{Mapper, MapperSnapshot};

/// NES 2.0 mapper 93 image with vertical mirroring, no PRG-RAM, 8 KiB of CHR-RAM and `banks`
/// 16 KiB banks of PRG-ROM. Each bank holds its number at $8000 and a routine `LDA #$40+bank;
/// STA $0310,X; RTS` at $8001. The last bank holds `program` at $E000, the reset target, a
/// table at $FF00 (`table[n] = n`, so register writes there are free of bus conflicts) and an
/// RTI at $FFF0 for NMI and IRQ.
fn image(banks: usize, program: &[u8]) -> Vec<u8> {
    let mut img = vec![b'N', b'E', b'S', 0x1A, banks as u8, 0, 0xD1, 0x58, 0, 0, 0, 0x07, 0, 0, 0, 0];
    let mut prg = vec![0xEA; banks * 0x4000];
    for (b, bank) in prg.chunks_mut(0x4000).enumerate() {
        bank[0] = b as u8;
        bank[1..7].copy_from_slice(&[0xA9, 0x40 + b as u8, 0x9D, 0x10, 0x03, 0x60]);
    }
    let fixed = (banks - 1) * 0x4000;
    prg[fixed + 0x2000..][..program.len()].copy_from_slice(program);
    for n in 0..0xF0u8 {
        prg[fixed + 0x3F00 + usize::from(n)] = n;
    }
    prg[fixed + 0x3FF0] = 0x40; // $FFF0 RTI
    prg[fixed + 0x3FFA..].copy_from_slice(&[0xF0, 0xFF, 0x00, 0xE0, 0xF0, 0xFF]);
    img.extend(prg);
    img
}

/// 128 KiB of PRG-ROM, as Shanghai and Fantasy Zone have.
fn cart(program: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(8, program)).unwrap()
}

/// NES 2.0 mapper 89 image: [`image`]'s PRG-ROM, horizontal mirroring in the header (as Mito
/// Koumon's says), and `chr_banks` 8 KiB banks of CHR-ROM holding [`chr_byte`].
fn image89(banks: usize, chr_banks: usize, program: &[u8]) -> Vec<u8> {
    let mut img = image(banks, program);
    img[5] = chr_banks as u8;
    img[6] = 0x90;
    img[11] = 0;
    img.extend((0..chr_banks * 0x2000).map(chr_byte));
    img
}

/// 128 KiB of PRG-ROM and of CHR-ROM, as Mito Koumon has.
fn cart89(program: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image89(8, 16, program)).unwrap()
}

/// Mapper 89's CHR-ROM byte at `offset`: [`pattern`] of the PPU address, with the high nibble
/// flipped by the bank number.
fn chr_byte(offset: usize) -> u8 {
    pattern(offset as u16 & 0x1FFF) ^ ((offset >> 13) as u8) << 4
}

/// The 8 KiB CHR-ROM bank that PPU $0000-$1FFF shows on mapper 89, from bytes in both pattern
/// tables; checks that the renderer's view agrees.
fn chr_bank(nes: &Nes) -> usize {
    let mapper = &nes.bus.mapper;
    let view = mapper.chr_view();
    for addr in (0..0x2000).step_by(0x3FF) {
        assert_eq!(view.read(addr), mapper.ppu_peek(addr), "${addr:04X} in the renderer's view");
    }
    let bank = usize::from((mapper.ppu_peek(0x0123) ^ pattern(0x0123)) >> 4);
    assert_eq!(mapper.ppu_peek(0x1FF0), chr_byte(bank * 0x2000 + 0x1FF0), "bank {bank} at $1FF0");
    bank
}

/// Is CIRAM page 1 shown in the nametables (mapper 89's one-screen mirroring)?
fn page_high(nes: &Nes) -> bool {
    match nes.bus.mapper.mirroring() {
        Mirroring::SingleScreenLow => false,
        Mirroring::SingleScreenHigh => true,
        m => panic!("{m:?} mirroring"),
    }
}

/// Writes `value` to the register through the table at $FF00, free of bus conflicts.
fn select(nes: &mut Nes, value: u8) {
    nes.bus.write_access(0xFF00 + u16::from(value), value);
}

/// Bank marker at $8000.
fn bank(nes: &Nes) -> u8 {
    nes.bus.peek(0x8000)
}

/// Does the CHR-RAM answer? Checks bytes in both pattern tables, which hold `fill`'s pattern
/// while it does and read the low byte of their address otherwise, and that the renderer's view
/// agrees.
fn chr_on(nes: &Nes) -> bool {
    let mapper = &nes.bus.mapper;
    let view = mapper.chr_view();
    for addr in (0..0x2000).step_by(0x3FF) {
        assert_eq!(view.read(addr), mapper.ppu_peek(addr), "${addr:04X} in the renderer's view");
    }
    let addrs = [0x0123u16, 0x1FF0];
    let reads = addrs.map(|a| mapper.ppu_peek(a));
    if reads == addrs.map(pattern) {
        return true;
    }
    assert_eq!(reads, [0x23, 0xF0], "open bus is the low byte of the address");
    false
}

/// What [`fill`] writes at PPU `addr`: never the low byte of the address.
fn pattern(addr: u16) -> u8 {
    addr as u8 ^ 0xA5 ^ (addr >> 8) as u8
}

/// Fills the pattern tables with [`pattern`] through the PPU's write path.
fn fill(nes: &mut Nes) {
    for addr in 0..0x2000 {
        nes.bus.mapper.ppu_write(addr, pattern(addr));
    }
}

#[test]
fn program_switches_banks_and_calls_into_them() {
    // For X in 0-7: latch X << 4 | 1 from a table of the games' kind, read the marker at $8000
    // into $0300+X and call the bank's routine.
    #[rustfmt::skip]
    let program = [
        0xA2, 0x00,                   // E000 LDX #$00
        0xBD, 0x20, 0xE0,             // E002 LDA $E020,X
        0x9D, 0x20, 0xE0,             // E005 STA $E020,X   ; latch X << 4 | 1
        0xAD, 0x00, 0x80,             // E008 LDA $8000
        0x9D, 0x00, 0x03,             // E00B STA $0300,X
        0x20, 0x01, 0x80,             // E00E JSR $8001
        0xE8,                         // E011 INX
        0xE0, 0x08,                   // E012 CPX #8
        0xD0, 0xEC,                   // E014 BNE $E002
        0x4C, 0x16, 0xE0,             // E016 JMP $E016
        0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA,
        0x01, 0x11, 0x21, 0x31, 0x41, 0x51, 0x61, 0x71, // E020 the table
    ];
    let mut nes = Nes::new(&cart(&program)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (93, "Sunsoft-2 (Sunsoft-3R)"));
    // Power-on state: bank 0 at $8000, the last bank fixed at $C000, the CHR-RAM off.
    assert_eq!(bank(&nes), 0);
    assert_eq!(nes.bus.peek(0xC000), 7);
    assert!(!chr_on(&nes));
    for _ in 0..10_000 {
        if nes.cpu.pc == 0xE016 {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, 0xE016, "program did not finish");
    for b in 0..8u16 {
        assert_eq!(nes.bus.peek(0x0300 + b), b as u8, "bank marker {b}");
        assert_eq!(nes.bus.peek(0x0310 + b), 0x40 + b as u8, "routine in bank {b}");
    }
    assert_eq!(nes.bus.peek(0xC000), 7, "the last bank stays at $C000");
    fill(&mut nes);
    assert!(chr_on(&nes));
}

#[test]
fn register_bits_and_bus_conflicts() {
    let mut nes = Nes::new(&cart(&[])).unwrap();
    select(&mut nes, 0x01);
    fill(&mut nes);
    // Bits 4-6 select the bank, bit 0 enables the CHR-RAM, and the others do nothing.
    for (value, expected) in [(0x31, (3, true)), (0x50, (5, false)), (0x8F, (0, true)), (0xFE, (7, false))] {
        nes.bus.write_access(0xFFFF, value); // $FFFF holds $FF: no conflict
        assert_eq!((bank(&nes), chr_on(&nes)), expected, "{value:#04X}");
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical, "the header's mirroring");
    }
    // The latch gets the value ANDed with the ROM byte at the address.
    nes.bus.write_access(0xFF21, 0x71);
    assert_eq!((bank(&nes), chr_on(&nes)), (2, true), "$71 & $21");
    nes.bus.write_access(0xFF70, 0xFF);
    assert_eq!((bank(&nes), chr_on(&nes)), (7, false), "$FF & $70");
    nes.bus.write_access(0xFF61, 0x10);
    assert_eq!((bank(&nes), chr_on(&nes)), (0, false), "$10 & $61");
    // Writes below $8000 do not reach it.
    select(&mut nes, 0x41);
    for addr in [0x4020, 0x5FFF, 0x6000, 0x7FFF] {
        nes.bus.write_access(addr, 0x20);
        assert_eq!((bank(&nes), chr_on(&nes)), (4, true), "${addr:04X}");
    }
}

#[test]
fn chr_ram_ignores_writes_while_off() {
    let mut nes = Nes::new(&cart(&[])).unwrap();
    select(&mut nes, 0x01);
    fill(&mut nes);
    select(&mut nes, 0x00);
    for addr in [0x0123, 0x1FF0] {
        nes.bus.mapper.ppu_write(addr, 0x5A);
    }
    select(&mut nes, 0x01);
    assert!(chr_on(&nes), "the writes while off left the RAM alone");
    // The CPU's path through $2006/$2007 too.
    let ppu_write = |nes: &mut Nes, addr: u16, value: u8| {
        nes.bus.write_access(0x2006, (addr >> 8) as u8);
        nes.bus.write_access(0x2006, addr as u8);
        nes.bus.write_access(0x2007, value);
    };
    let ppu_read = |nes: &mut Nes, addr: u16| {
        nes.bus.write_access(0x2006, (addr >> 8) as u8);
        nes.bus.write_access(0x2006, addr as u8);
        nes.bus.read_access(0x2007); // fills the read buffer
        nes.bus.read_access(0x2007)
    };
    select(&mut nes, 0x00);
    ppu_write(&mut nes, 0x0456, 0x77);
    assert_eq!(ppu_read(&mut nes, 0x0456), 0x56, "open bus");
    select(&mut nes, 0x01);
    assert_eq!(ppu_read(&mut nes, 0x0456), pattern(0x0456), "write while off");
    ppu_write(&mut nes, 0x0456, 0x77);
    assert_eq!(ppu_read(&mut nes, 0x0456), 0x77, "write while on");
}

#[test]
fn smaller_prg_rom_ignores_the_high_bits() {
    // 32 KiB: two banks, the second one fixed at $C000.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(2, &[])).unwrap()).unwrap();
    assert_eq!(nes.bus.peek(0xC000), 1);
    for (value, expected) in [(0x31, 1), (0x21, 0), (0x71, 1), (0x40, 0)] {
        select(&mut nes, value);
        assert_eq!(bank(&nes), expected, "latch {value:#04X}");
    }
    // 16 KiB: the same bank in both windows.
    let mut img = image(1, &[]);
    let nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!([bank(&nes), nes.bus.peek(0xC000)], [0, 0]);
    // More than the three bank bits address is not this board.
    img[4] = 16;
    img.splice(16..16, vec![0xEA; 15 * 0x4000]);
    let err = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("mapper 93 PRG-ROM"), "256 KiB PRG-ROM: {err}");
}

#[test]
fn images_with_other_chr_are_refused_or_taken_alike() {
    // 16 KiB of CHR-RAM: the board has one 8 KiB chip.
    let mut img = image(8, &[]);
    img[11] = 0x08;
    let err = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("mapper 93 boards have 8 KiB of CHR"), "16 KiB CHR-RAM: {err}");
    // 8 KiB of CHR-ROM answers while bit 0 is set, like the RAM.
    let mut img = image(8, &[]);
    img[5] = 1;
    img[11] = 0;
    img.extend((0..0x2000).map(pattern));
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert!(!chr_on(&nes));
    select(&mut nes, 0x11);
    assert!(chr_on(&nes));
    nes.bus.mapper.ppu_write(0x0123, 0);
    assert!(chr_on(&nes), "CHR-ROM takes no writes");
}

#[test]
fn save_state_restores_the_latch_and_chr_ram() {
    let mut nes = Nes::new(&cart(&[])).unwrap();
    select(&mut nes, 0x31);
    fill(&mut nes);
    let state = nes.save_state();
    select(&mut nes, 0x61);
    nes.bus.mapper.ppu_write(0x0123, 0);
    select(&mut nes, 0x60);
    nes.load_state(&state).unwrap();
    assert_eq!(bank(&nes), 3);
    assert!(chr_on(&nes));
    assert_eq!(nes.bus.read_access(0x8001), 0xA9, "the bank is mapped for the CPU too");
    nes.power_on();
    assert_eq!(bank(&nes), 0);
    assert!(!chr_on(&nes), "power-on latch 0");

    // States of other boards and impossible ones are refused.
    let m = &mut nes.bus.mapper;
    let ram = Some(vec![0; 0x2000]);
    assert!(m.restore(&MapperSnapshot::Uxrom { bank: 0, chr_ram: ram.clone() }).is_err(), "mapper 2 state");
    assert!(m.restore(&MapperSnapshot::Sunsoft2 { latch: 0x02, chr_ram: ram.clone() }).is_err(), "unused bit");
    assert!(m.restore(&MapperSnapshot::Sunsoft2 { latch: 0x71, chr_ram: None }).is_err(), "no CHR-RAM");
    assert!(m.restore(&MapperSnapshot::Sunsoft2 { latch: 0x71, chr_ram: ram }).is_ok());
}

// ---------------------------------------------------------------------- mapper 89

#[test]
fn mapper_89_register_bits_and_bus_conflicts() {
    let mut nes = Nes::new(&cart89(&[])).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (89, "Sunsoft-2 (Sunsoft-3)"));
    // Power-on state: PRG bank 0 at $8000, the last bank fixed at $C000, CHR bank 0, CIRAM
    // page 0, whatever the header's mirroring.
    assert_eq!((bank(&nes), chr_bank(&nes), page_high(&nes)), (0, 0, false));
    assert_eq!(nes.bus.peek(0xC000), 7);
    // `CPPP MCCC`: the CHR bank is bit 7 above bits 0-2.
    for (value, expected) in [
        (0x01, (0, 1, false)),
        (0x07, (0, 7, false)),
        (0x08, (0, 0, true)),
        (0x80, (0, 8, false)),
        (0x87, (0, 15, false)),
        (0x70, (7, 0, false)),
        (0x5A, (5, 2, true)),
        (0xA5, (2, 13, false)),
        (0xFF, (7, 15, true)),
    ] {
        nes.bus.write_access(0xFFFF, value); // $FFFF holds $FF: no conflict
        assert_eq!((bank(&nes), chr_bank(&nes), page_high(&nes)), expected, "{value:#04X}");
        assert_eq!(nes.bus.peek(0xC000), 7, "the last bank stays at $C000");
    }
    // The latch gets the value ANDed with the ROM byte at the address.
    nes.bus.write_access(0xFF5A, 0xFF);
    assert_eq!((bank(&nes), chr_bank(&nes), page_high(&nes)), (5, 2, true), "$FF & $5A");
    nes.bus.write_access(0xFF21, 0xA5);
    assert_eq!((bank(&nes), chr_bank(&nes), page_high(&nes)), (2, 1, false), "$A5 & $21");
    // Writes below $8000 do not reach it.
    for addr in [0x4020, 0x5FFF, 0x6000, 0x7FFF] {
        nes.bus.write_access(addr, 0xFF);
        assert_eq!((bank(&nes), chr_bank(&nes), page_high(&nes)), (2, 1, false), "${addr:04X}");
    }
}

#[test]
fn mapper_89_shows_the_ciram_page_in_all_four_nametables() {
    let mut nes = Nes::new(&cart89(&[])).unwrap();
    let ppu_write = |nes: &mut Nes, addr: u16, value: u8| {
        nes.bus.write_access(0x2006, (addr >> 8) as u8);
        nes.bus.write_access(0x2006, addr as u8);
        nes.bus.write_access(0x2007, value);
    };
    let ppu_read = |nes: &mut Nes, addr: u16| {
        nes.bus.write_access(0x2006, (addr >> 8) as u8);
        nes.bus.write_access(0x2006, addr as u8);
        nes.bus.read_access(0x2007); // fills the read buffer
        nes.bus.read_access(0x2007)
    };
    // Each page gets its own byte through a different nametable.
    ppu_write(&mut nes, 0x2C45, 0x11);
    select(&mut nes, 0x08);
    ppu_write(&mut nes, 0x2045, 0x22);
    for (latch, value) in [(0x00, 0x11), (0x08, 0x22), (0xF7, 0x11), (0x88, 0x22)] {
        select(&mut nes, latch);
        for nametable in [0x2000, 0x2400, 0x2800, 0x2C00] {
            assert_eq!(ppu_read(&mut nes, nametable + 0x45), value, "latch {latch:#04X}, ${nametable:04X}");
        }
    }
}

#[test]
fn mapper_89_smaller_and_refused_images() {
    // 32 KiB of CHR-ROM: four banks, chosen by bits 0-1.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image89(8, 4, &[])).unwrap()).unwrap();
    for (value, expected) in [(0x07, 3), (0x80, 0), (0x86, 2), (0x05, 1)] {
        select(&mut nes, value);
        assert_eq!(chr_bank(&nes), expected, "latch {value:#04X}");
    }
    // CHR-ROM takes no writes.
    nes.bus.mapper.ppu_write(0x0123, 0);
    assert_eq!(chr_bank(&nes), 1, "CHR-ROM takes no writes");
    // 32 KiB of PRG-ROM ignores the high bank bits; the header's vertical mirroring is ignored
    // too.
    let mut img = image89(2, 16, &[]);
    img[6] |= 0x01;
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!(nes.bus.peek(0xC000), 1);
    for (value, expected) in [(0x31, 1), (0x28, 0), (0x71, 1)] {
        select(&mut nes, value);
        assert_eq!((bank(&nes), page_high(&nes)), (expected, value & 0x08 != 0), "latch {value:#04X}");
    }
    // More than the three PRG bank bits or the four CHR bank bits address is not this board.
    let mut img = image89(8, 16, &[]);
    img[4] = 16;
    img.splice(16..16, vec![0xEA; 8 * 0x4000]);
    let err = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("mapper 89 PRG-ROM"), "256 KiB PRG-ROM: {err}");
    let img = image89(8, 32, &[]);
    let err = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("mapper 89 takes 8 to 128 KiB of CHR"), "256 KiB CHR-ROM: {err}");
}

#[test]
fn mapper_89_save_state_restores_the_latch() {
    let mut nes = Nes::new(&cart89(&[])).unwrap();
    select(&mut nes, 0xDB); // 1101 1011
    let state = nes.save_state();
    select(&mut nes, 0x24);
    nes.load_state(&state).unwrap();
    assert_eq!((bank(&nes), chr_bank(&nes), page_high(&nes)), (5, 11, true));
    assert_eq!(nes.bus.read_access(0x8001), 0xA9, "the bank is mapped for the CPU too");
    nes.power_on();
    assert_eq!((bank(&nes), chr_bank(&nes), page_high(&nes)), (0, 0, false), "power-on latch 0");

    // Every bit is the board's; a state with CHR-RAM is not.
    let m = &mut nes.bus.mapper;
    assert!(m.restore(&MapperSnapshot::Sunsoft2 { latch: 0xFF, chr_ram: Some(vec![0; 0x2000]) }).is_err(), "CHR-RAM");
    assert!(m.restore(&MapperSnapshot::Sunsoft2 { latch: 0xFF, chr_ram: None }).is_ok());
    assert_eq!(m.chr_view().read(0x0123), chr_byte(15 * 0x2000 + 0x0123));
}

// ---------------------------------------------------------------------- lazy PPU

/// Everything the program can observe, plus the picture.
fn observable(nes: &Nes) -> (Vec<u8>, Vec<u8>, Vec<u16>, String, u64) {
    let c = &nes.cpu;
    let regs = vec![c.a, c.x, c.y, c.s, c.p, c.pc as u8, (c.pc >> 8) as u8];
    let ram = nes.bus.arena.region_dump(Region::Ram);
    (regs, ram, nes.frame_buffer().to_vec(), format!("{:?}", nes.bus.mapper.snapshot()), nes.cycles())
}

/// With the background on and 8x16 sprites on both pattern tables, the main loop writes latch
/// `X & mask` and switches PRG banks every 20 CPU cycles, at a different dot of every scanline.
/// The PPU runs lazily and is caught up before each register write; one stepped dot by dot, and
/// one caught up at every dot, must give the same picture. The program fills CIRAM page 0, and
/// with `both_pages` page 1 too, with tiles.
fn assert_writes_render_like_dot_by_dot(cart: impl Fn(&[u8]) -> Cartridge, mask: u8, both_pages: bool) {
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xAD, 0x01, 0xFF, 0x8D, 0x01, 0xFF, // LDA $FF01 STA $FF01 ; CHR-RAM on, or CHR bank 1
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x12, 0x0F, 0x27, 0x19, 0x30] {
        code.extend_from_slice(&[0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0xA9, 0x00, 0x8D, 0x06, 0x20, 0x8D, 0x06, 0x20, // $2006 = $0000
        0xA0, 0x20, 0xA2, 0x00,       // LDY #$20 LDX #0
        0x8A, 0x49, 0xA5, 0x8D, 0x07, 0x20, // TXA EOR #$A5 STA $2007 ; patterns
        0xE8, 0xD0, 0xF7,             // INX BNE *-9
        0x88, 0xD0, 0xF4,             // DEY BNE *-12
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA0, 0x04,                   // LDY #4 (X is 0)
        0x8A, 0x8D, 0x07, 0x20,       // TXA STA $2007   ; tiles and attributes
        0xE8, 0xD0, 0xF9,             // INX BNE *-7
        0x88, 0xD0, 0xF6,             // DEY BNE *-10
    ]);
    if both_pages {
        #[rustfmt::skip]
        code.extend_from_slice(&[
            0xAD, 0x09, 0xFF, 0x8D, 0x09, 0xFF, // LDA $FF09 STA $FF09 ; CIRAM page 1
            0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
            0xA0, 0x04,                   // LDY #4 (X is 0)
            0x8A, 0x49, 0x5A, 0x8D, 0x07, 0x20, // TXA EOR #$5A STA $2007 ; other tiles
            0xE8, 0xD0, 0xF7,             // INX BNE *-9
            0x88, 0xD0, 0xF4,             // DEY BNE *-12
        ]);
    }
    #[rustfmt::skip]
    code.extend_from_slice(&[
        // OAM: 64 sprites in a grid, tile = index, so even and odd tiles take both tables.
        0x8A, 0x29, 0xF0, 0x8D, 0x04, 0x20, // TXA AND #$F0 STA $2004 ; Y
        0x8A, 0x8D, 0x04, 0x20,       // TXA STA $2004   ; tile
        0xA9, 0x00, 0x8D, 0x04, 0x20, // LDA #0 STA $2004 ; attributes
        0x8A, 0x0A, 0x0A, 0x0A, 0x0A, 0x8D, 0x04, 0x20, // TXA ASL x4 STA $2004 ; X
        0xE8, 0xE0, 0x40, 0xD0, 0xE4, // INX CPX #64 BNE
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x20, 0x8D, 0x00, 0x20, // 8x16 sprites, background at $0000
        0xA9, 0x1E, 0x8D, 0x01, 0x20, // background and sprites on
    ]);
    let main = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0x8A, 0x29, mask, 0xA8,       // TXA AND #mask TAY
        0xB9, 0x00, 0xFF,             // LDA $FF00,Y
        0x99, 0x00, 0xFF,             // STA $FF00,Y     ; latch Y
        0xE8,                         // INX
        0x4C, main as u8, (main >> 8) as u8, // JMP main
    ]);
    let cart = cart(&code);
    let mut fast = Nes::new(&cart).unwrap();
    let mut dots = Nes::new(&cart).unwrap();
    dots.bus.ppu.fast_path = false;
    let mut lockstep = Nes::new(&cart).unwrap();
    lockstep.bus.set_ppu_lockstep(true);
    let mut pictures = Vec::new();
    for frame in 0..10 {
        fast.run_frame();
        dots.run_frame();
        lockstep.run_frame();
        let a = observable(&fast);
        for (other, what) in [(&dots, "dot by dot"), (&lockstep, "caught up at every dot")] {
            let b = observable(other);
            assert!(a.4 == b.4 && a.0 == b.0, "frame {frame}, {what}: CPU differs");
            assert!(a.1 == b.1, "frame {frame}, {what}: RAM differs");
            assert!(a.3 == b.3, "frame {frame}, {what}: mapper differs\n{}\n{}", a.3, b.3);
            assert!(a.2 == b.2, "frame {frame}, {what}: pixels differ");
        }
        pictures.push(a.2);
    }
    // The writes showed: the picture has more than one color, and the loop ran into it.
    let last = pictures.last().unwrap();
    assert!(last.iter().any(|&p| p != last[0]), "blank picture");
    assert!(fast.cpu.pc >= main && fast.cpu.pc < main + 14, "main loop at {:04X}", fast.cpu.pc);
}

/// Mapper 93: PRG bank Y >> 4, the CHR-RAM on if Y is odd.
#[test]
fn mid_frame_chr_enable_writes_render_like_dot_by_dot() {
    assert_writes_render_like_dot_by_dot(cart, 0x71, false);
}

/// Mapper 89: every bit, so the CHR-ROM bank and the CIRAM page switch too. The table at $FF00
/// ends at $EF; latches from $F0 up take the bytes at $FFF0-$FFF9 instead, which are bank
/// numbers too. Its writes to the CHR-ROM are ignored.
#[test]
fn mid_frame_chr_bank_and_page_writes_render_like_dot_by_dot() {
    assert_writes_render_like_dot_by_dot(cart89, 0xF9, true);
}
