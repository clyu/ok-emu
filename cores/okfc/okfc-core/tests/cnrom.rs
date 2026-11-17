//! Mapper 3 (CNROM): CHR bank switching, bus conflicts, PRG mirroring, CHR-RAM banks, save
//! states, and mid-frame bank switches with a lazily run PPU.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::Cartridge;
use okfc_core::mapper::Mapper;

/// Number of 8 KiB CHR-ROM banks of the test board (64 KiB, more than the original 32 KiB).
const BANKS: usize = 8;

/// NES 2.0 CNROM image with vertical mirroring and `prg_kib` of PRG-ROM. `program` starts at
/// $8000 and is the reset target; $FF00 holds a bank table (`table[n] = n`, so bank writes
/// are free of bus conflicts) and $FFF0 an RTI for NMI and IRQ. Each 8 KiB CHR-ROM bank
/// holds its number at $0000, `$80 | bank` at $1FFF and a bank-specific pattern elsewhere.
fn image(prg_kib: usize, chr_banks: usize, submapper: u8, program: &[u8]) -> Vec<u8> {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg_kib / 16) as u8, chr_banks as u8, 0x31, 0x08];
    img.extend_from_slice(&[submapper << 4, 0, 0, 0, 0, 0, 0, 0]);
    let mut prg = vec![0xEA; prg_kib * 1024];
    prg[..program.len()].copy_from_slice(program);
    let top = prg.len() - 0x100;
    for n in 0..0xF0u8 {
        prg[top + usize::from(n)] = n;
    }
    prg[top + 0xF0] = 0x40; // $FFF0 RTI
    prg[top + 0xFA..].copy_from_slice(&[0xF0, 0xFF, 0x00, 0x80, 0xF0, 0xFF]);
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

fn cart(submapper: u8, program: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(32, BANKS, submapper, program)).unwrap()
}

/// Bank number seen at PPU $0000 (and checked against $1FFF).
fn chr_bank(nes: &Nes) -> u8 {
    let bank = nes.bus.mapper.ppu_peek(0x0000);
    assert_eq!(nes.bus.mapper.ppu_peek(0x1FFF), 0x80 | bank, "whole 8 KiB window switched");
    bank
}

#[test]
fn program_reads_every_chr_bank_through_ppudata() {
    #[rustfmt::skip]
    let program = [
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 8000 BIT $2002 / BPL $8000
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 8005 BIT $2002 / BPL $8005
        0xA2, 0x00,                   // 800A LDX #$00
        0xBD, 0x00, 0xFF,             // 800C LDA $FF00,X
        0x9D, 0x00, 0xFF,             // 800F STA $FF00,X   ; select CHR bank X
        0xA9, 0x00,                   // 8012 LDA #$00
        0x8D, 0x06, 0x20,             // 8014 STA $2006
        0x8D, 0x06, 0x20,             // 8017 STA $2006     ; PPU address $0000
        0xAD, 0x07, 0x20,             // 801A LDA $2007     ; fills the read buffer
        0xAD, 0x07, 0x20,             // 801D LDA $2007
        0x9D, 0x00, 0x03,             // 8020 STA $0300,X
        0xE8,                         // 8023 INX
        0xE0, BANKS as u8,            // 8024 CPX #BANKS
        0xD0, 0xE4,                   // 8026 BNE $800C
        0x4C, 0x28, 0x80,             // 8028 JMP $8028
    ];
    let mut nes = Nes::new(&cart(0, &program)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (3, "CNROM"));
    assert_eq!(chr_bank(&nes), 0, "power-on bank");
    for _ in 0..100_000 {
        if nes.cpu.pc == 0x8028 {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, 0x8028, "program did not finish");
    for b in 0..BANKS as u16 {
        assert_eq!(nes.bus.peek(0x0300 + b), b as u8, "CHR bank {b}");
    }
    assert_eq!(chr_bank(&nes), (BANKS - 1) as u8);
}

#[test]
fn bus_conflicts_only_on_submapper_2() {
    // $FF01 holds 1: writing 7 there latches 7 & 1 = 1 with bus conflicts.
    let mut with = Nes::new(&cart(2, &[])).unwrap();
    with.bus.write_access(0xFF01, 7);
    assert_eq!(chr_bank(&with), 1);
    let mut without = Nes::new(&cart(0, &[])).unwrap();
    without.bus.write_access(0xFF01, 7);
    assert_eq!(chr_bank(&without), 7);
    // Bank numbers wrap at the bank count; any address in $8000-$FFFF selects.
    without.bus.write_access(0x8000, 9);
    assert_eq!(chr_bank(&without), 1);
    // Writes below $8000 do not.
    without.bus.write_access(0x5000, 3);
    without.bus.write_access(0x7000, 3);
    assert_eq!(chr_bank(&without), 1);
}

#[test]
fn prg_rom_is_unbanked_and_16_kib_is_mirrored() {
    let mut img = image(16, 4, 0, &[0xA5, 0x5A]);
    let nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!([nes.bus.peek(0x8000), nes.bus.peek(0x8001)], [0xA5, 0x5A]);
    assert_eq!([nes.bus.peek(0xC000), nes.bus.peek(0xC001)], [0xA5, 0x5A]);
    // Only 16 and 32 KiB of PRG-ROM exist on these boards.
    img[4] = 4;
    img.splice(16..16, vec![0xEA; 0xC000]);
    assert!(Mapper::new(&Cartridge::from_bytes(&img).unwrap()).is_err(), "64 KiB PRG-ROM");
}

#[test]
fn chr_ram_is_banked_too() {
    // NES 2.0 with 32 KiB of CHR-RAM (shift count 9) and no CHR-ROM.
    let mut img = image(32, 0, 0, &[]);
    img[11] = 0x09;
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!(nes.bus.mapper.chr_len(), 0x8000);
    for bank in 0..4u8 {
        nes.bus.write_access(0x8000, bank);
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
fn save_state_restores_the_bank() {
    let mut nes = Nes::new(&cart(0, &[])).unwrap();
    nes.bus.write_access(0xFF03, 3);
    let state = nes.save_state();
    nes.bus.write_access(0xFF05, 5);
    assert_eq!(chr_bank(&nes), 5);
    nes.load_state(&state).unwrap();
    assert_eq!(chr_bank(&nes), 3);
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

/// With rendering on, the main loop switches the CHR bank every 20 CPU cycles, at a different
/// dot of every scanline. The PPU runs lazily and is caught up before each bank write; a PPU
/// caught up at every dot must give the same picture.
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
        0x8A, 0x29, 0x07, 0xA8,       // TXA AND #7 TAY
        0xB9, 0x00, 0xFF,             // LDA $FF00,Y
        0x99, 0x00, 0xFF,             // STA $FF00,Y     ; select CHR bank Y
        0xE8,                         // INX
        0x4C, main as u8, (main >> 8) as u8, // JMP main
    ]);
    let cart = cart(0, &code);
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
