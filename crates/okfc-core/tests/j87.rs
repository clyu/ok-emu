//! Mapper 87 (J87): the latch at $6000-$7FFF and its reversed bits, no PRG-RAM whatever the
//! header says, PRG mirroring, smaller CHR, save states, and mid-frame bank switches with a
//! lazily run PPU.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::Cartridge;
use okfc_core::mapper::Mapper;

/// The latch value that selects each 8 KiB CHR bank: bit 0 is the high bit of the bank
/// number, bit 1 the low one.
const SELECT: [u8; 4] = [0, 2, 1, 3];

/// NES 2.0 mapper 87 image with vertical mirroring, no PRG-RAM, `prg_kib` of PRG-ROM and
/// `chr_banks` 8 KiB banks of CHR-ROM. `program` starts at $8000 and is the reset target;
/// $FFF0 holds an RTI for NMI and IRQ. Each CHR bank holds its number at $0000, `$80 | bank`
/// at $1FFF and a bank-specific pattern elsewhere.
fn image(prg_kib: usize, chr_banks: usize, program: &[u8]) -> Vec<u8> {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg_kib / 16) as u8, chr_banks as u8, 0x71, 0x58];
    img.extend_from_slice(&[0; 8]);
    let mut prg = vec![0xEA; prg_kib * 1024];
    prg[..program.len()].copy_from_slice(program);
    let top = prg.len() - 0x10;
    prg[top] = 0x40; // $FFF0 RTI
    prg[top + 0x0A..].copy_from_slice(&[0xF0, 0xFF, 0x00, 0x80, 0xF0, 0xFF]);
    img.extend(prg);
    img.extend((0..chr_banks * 0x2000).map(|i| {
        let bank = (i / 0x2000) as u8;
        match i % 0x2000 {
            0 => bank,
            0x1FFF => 0x80 | bank,
            _ => (i as u32).wrapping_mul(37) as u8 ^ bank.wrapping_mul(11),
        }
    }));
    img
}

/// 32 KiB of PRG-ROM and 32 KiB of CHR-ROM, as on the JF-09 and JF-10.
fn cart(program: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(32, 4, program)).unwrap()
}

/// Bank number seen at PPU $0000 (and checked against $1FFF).
fn chr_bank(nes: &Nes) -> u8 {
    let bank = nes.bus.mapper.ppu_peek(0x0000);
    assert_eq!(nes.bus.mapper.ppu_peek(0x1FFF), 0x80 | bank, "whole 8 KiB window switched");
    bank
}

#[test]
fn program_reads_every_chr_bank_through_ppudata() {
    // Latch values 0-3 select banks 0, 2, 1, 3.
    #[rustfmt::skip]
    let program = [
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 8000 BIT $2002 / BPL $8000
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 8005 BIT $2002 / BPL $8005
        0xA2, 0x00,                   // 800A LDX #$00
        0x8E, 0x00, 0x60,             // 800C STX $6000     ; latch X
        0xA9, 0x00,                   // 800F LDA #$00
        0x8D, 0x06, 0x20,             // 8011 STA $2006
        0x8D, 0x06, 0x20,             // 8014 STA $2006     ; PPU address $0000
        0xAD, 0x07, 0x20,             // 8017 LDA $2007     ; fills the read buffer
        0xAD, 0x07, 0x20,             // 801A LDA $2007
        0x9D, 0x00, 0x03,             // 801D STA $0300,X
        0xE8,                         // 8020 INX
        0xE0, 0x04,                   // 8021 CPX #4
        0xD0, 0xE7,                   // 8023 BNE $800C
        0x4C, 0x25, 0x80,             // 8025 JMP $8025
    ];
    let mut nes = Nes::new(&cart(&program)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (87, "J87"));
    assert_eq!(chr_bank(&nes), 0, "power-on bank");
    for _ in 0..100_000 {
        if nes.cpu.pc == 0x8025 {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, 0x8025, "program did not finish");
    for value in 0..4u16 {
        assert_eq!(nes.bus.peek(0x0300 + value), SELECT[usize::from(value)], "latch {value}");
    }
    assert_eq!(chr_bank(&nes), 3);
}

#[test]
fn the_latch_takes_all_of_6000_7fff_and_nothing_else() {
    let mut nes = Nes::new(&cart(&[])).unwrap();
    for (addr, value) in [(0x6000, 2), (0x7FFF, 1), (0x6A55, 3)] {
        nes.bus.write_access(addr, value);
        assert_eq!(chr_bank(&nes), SELECT[usize::from(value)], "${addr:04X} = {value}");
    }
    // Only the two low bits count.
    nes.bus.write_access(0x7000, 0xFE);
    assert_eq!(chr_bank(&nes), SELECT[2]);
    // Writes outside $6000-$7FFF do not reach it.
    for addr in [0x4020, 0x5FFF, 0x8000, 0xC000, 0xFFFF] {
        nes.bus.write_access(addr, 3);
        assert_eq!(chr_bank(&nes), SELECT[2], "${addr:04X}");
    }
}

#[test]
fn there_is_no_prg_ram_whatever_the_header_says() {
    // An iNES 1.0 header with the battery bit: such headers give 8 KiB of PRG-RAM, which would
    // take the latch's writes.
    let mut img = image(32, 4, &[]);
    img[6] = 0x73;
    img[7] = 0x50;
    let cart = Cartridge::from_bytes(&img).unwrap();
    assert_eq!(cart.header.total_prg_ram(), 0x2000);
    let mut nes = Nes::new(&cart).unwrap();
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
    assert!(nes.battery_ram().is_empty(), "nothing for the battery to keep");
    nes.bus.write_access(0x6000, 1);
    assert_eq!(chr_bank(&nes), 2, "the write reached the latch");
    // Reads are open bus.
    for addr in [0x6000, 0x7FFF] {
        nes.bus.open_bus = 0x60;
        assert_eq!(nes.bus.read_access(addr), 0x60, "${addr:04X}");
    }
}

#[test]
fn smaller_chr_ignores_the_high_bit() {
    // 16 KiB, as on most boards: bit 0 selects nothing.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(32, 2, &[])).unwrap()).unwrap();
    for (value, bank) in [(1, 0), (2, 1), (3, 1), (0, 0)] {
        nes.bus.write_access(0x6000, value);
        assert_eq!(chr_bank(&nes), bank, "latch {value}");
    }
    // More than the two bits address is not a J87 board.
    let img = image(32, 8, &[]);
    assert!(Mapper::new(&Cartridge::from_bytes(&img).unwrap()).is_err(), "64 KiB CHR-ROM");
}

#[test]
fn prg_rom_is_unbanked_and_16_kib_is_mirrored() {
    let mut img = image(16, 2, &[0xA5, 0x5A]);
    let nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!([nes.bus.peek(0x8000), nes.bus.peek(0x8001)], [0xA5, 0x5A]);
    assert_eq!([nes.bus.peek(0xC000), nes.bus.peek(0xC001)], [0xA5, 0x5A]);
    // Only 16 and 32 KiB of PRG-ROM exist on these boards.
    img[4] = 4;
    img.splice(16..16, vec![0xEA; 0xC000]);
    assert!(Mapper::new(&Cartridge::from_bytes(&img).unwrap()).is_err(), "64 KiB PRG-ROM");
}

#[test]
fn save_state_restores_the_bank() {
    let mut nes = Nes::new(&cart(&[])).unwrap();
    nes.bus.write_access(0x6000, 1);
    let state = nes.save_state();
    nes.bus.write_access(0x6000, 3);
    assert_eq!(chr_bank(&nes), 3);
    nes.load_state(&state).unwrap();
    assert_eq!(chr_bank(&nes), 2);
    nes.power_on();
    assert_eq!(chr_bank(&nes), 0);
}

// ---------------------------------------------------------------------- lazy PPU

/// Everything the program can observe, plus the picture.
fn observable(nes: &Nes) -> (Vec<u8>, Vec<u8>, Vec<u16>, String, u64) {
    let c = &nes.cpu;
    let regs = vec![c.a, c.x, c.y, c.s, c.p, c.pc as u8, (c.pc >> 8) as u8];
    let ram = nes.bus.arena.region_dump(Region::Ram);
    (regs, ram, nes.frame_buffer().to_vec(), format!("{:?}", nes.bus.mapper.snapshot()), nes.cycles())
}

/// With rendering on, the main loop switches the CHR bank every 12 CPU cycles, at a different
/// dot of every scanline, through a mirror of the latch. The PPU runs lazily and is caught up
/// before each latch write; a PPU caught up at every dot must give the same picture.
#[test]
fn mid_frame_bank_switches_match_a_lockstep_ppu() {
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x12, 0x0F, 0x27, 0x19, 0x30] {
        code.extend_from_slice(&[0xA9, color, 0x8D, 0x07, 0x20]);
    }
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $2000
        0xA0, 0x04, 0xA2, 0x00,       // LDY #4 LDX #0
        0x8A, 0x8D, 0x07, 0x20,       // TXA STA $2007   ; tiles and attributes
        0xE8, 0xD0, 0xF9,             // INX BNE *-7
        0x88, 0xD0, 0xF6,             // DEY BNE *-10
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x1E, 0x8D, 0x01, 0x20, // background and sprites on
    ]);
    let main = 0x8000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0x8A,                         // TXA
        0x9D, 0x00, 0x7F,             // STA $7F00,X     ; latch X
        0xE8,                         // INX
        0x4C, main as u8, (main >> 8) as u8, // JMP main
    ]);
    let cart = cart(&code);
    let mut fast = Nes::new(&cart).unwrap();
    let mut slow = Nes::new(&cart).unwrap();
    slow.bus.set_ppu_lockstep(true);
    for frame in 0..10 {
        fast.run_frame();
        slow.run_frame();
        let (a, b) = (observable(&fast), observable(&slow));
        assert!(a.4 == b.4 && a.0 == b.0, "frame {frame}: CPU differs");
        assert!(a.1 == b.1, "frame {frame}: RAM differs");
        assert!(a.3 == b.3, "frame {frame}: mapper differs\n{}\n{}", a.3, b.3);
        assert!(a.2 == b.2, "frame {frame}: pixels differ");
    }
}
