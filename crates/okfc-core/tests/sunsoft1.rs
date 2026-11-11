//! Mapper 184 (Sunsoft-1): the latch at $6000-$7FFF and its two 4 KiB CHR banks, the upper one
//! always among banks 4-7, no PRG-RAM whatever the header says, PRG mirroring, smaller CHR,
//! save states, and mid-frame bank switches with a lazily run PPU.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::Cartridge;
use okfc_core::mapper::Mapper;

/// NES 2.0 mapper 184 image with vertical mirroring, no PRG-RAM, `prg_kib` of PRG-ROM and
/// `chr_banks` 4 KiB banks of CHR-ROM. `program` starts at $8000 and is the reset target;
/// $FFF0 holds an RTI for NMI and IRQ. Each CHR bank holds its number at its first byte,
/// `$80 | bank` at its last and a bank-specific pattern elsewhere.
fn image(prg_kib: usize, chr_banks: usize, program: &[u8]) -> Vec<u8> {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg_kib / 16) as u8, (chr_banks / 2) as u8, 0x81, 0xB8];
    img.extend_from_slice(&[0; 8]);
    let mut prg = vec![0xEA; prg_kib * 1024];
    prg[..program.len()].copy_from_slice(program);
    let top = prg.len() - 0x10;
    prg[top] = 0x40; // $FFF0 RTI
    prg[top + 0x0A..].copy_from_slice(&[0xF0, 0xFF, 0x00, 0x80, 0xF0, 0xFF]);
    img.extend(prg);
    img.extend((0..chr_banks * 0x1000).map(|i| {
        let bank = (i / 0x1000) as u8;
        match i % 0x1000 {
            0 => bank,
            0x0FFF => 0x80 | bank,
            _ => (i as u32).wrapping_mul(37) as u8 ^ bank.wrapping_mul(11),
        }
    }));
    img
}

/// 32 KiB of PRG-ROM and 32 KiB of CHR-ROM, as The Wing of Madoola has.
fn cart(program: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(32, 8, program)).unwrap()
}

/// Bank numbers seen at PPU $0000 and $1000 (and checked against the last byte of each
/// pattern table, and against the view the renderer reads).
fn chr_banks(nes: &Nes) -> [u8; 2] {
    let mapper = &nes.bus.mapper;
    let view = mapper.chr_view();
    for addr in (0..0x2000).step_by(0x3FF) {
        assert_eq!(view.read(addr), mapper.ppu_peek(addr), "${addr:04X} in the renderer's view");
    }
    [0x0000, 0x1000].map(|base| {
        let bank = mapper.ppu_peek(base);
        assert_eq!(mapper.ppu_peek(base + 0x0FFF), 0x80 | bank, "whole 4 KiB at ${base:04X} switched");
        bank
    })
}

#[test]
fn program_reads_every_chr_bank_through_ppudata() {
    // Latch X * $11 for X in 0-7: banks X and 4 | (X & 3), read at $0000 and $1000.
    #[rustfmt::skip]
    let program = [
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 8000 BIT $2002 / BPL $8000
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 8005 BIT $2002 / BPL $8005
        0xA2, 0x00,                   // 800A LDX #$00
        0x8A, 0x0A, 0x0A, 0x0A, 0x0A, // 800C TXA ASL ASL ASL ASL
        0x86, 0x00, 0x05, 0x00,       // 8011 STX $00 ORA $00
        0x8D, 0x00, 0x60,             // 8015 STA $6000     ; latch X * $11
        0xA9, 0x00,                   // 8018 LDA #$00
        0x8D, 0x06, 0x20,             // 801A STA $2006
        0x8D, 0x06, 0x20,             // 801D STA $2006     ; PPU address $0000
        0xAD, 0x07, 0x20,             // 8020 LDA $2007     ; fills the read buffer
        0xAD, 0x07, 0x20,             // 8023 LDA $2007
        0x9D, 0x00, 0x03,             // 8026 STA $0300,X
        0xA9, 0x10,                   // 8029 LDA #$10
        0x8D, 0x06, 0x20,             // 802B STA $2006
        0xA9, 0x00,                   // 802E LDA #$00
        0x8D, 0x06, 0x20,             // 8030 STA $2006     ; PPU address $1000
        0xAD, 0x07, 0x20,             // 8033 LDA $2007
        0xAD, 0x07, 0x20,             // 8036 LDA $2007
        0x9D, 0x10, 0x03,             // 8039 STA $0310,X
        0xE8,                         // 803C INX
        0xE0, 0x08,                   // 803D CPX #8
        0xD0, 0xCB,                   // 803F BNE $800C
        0x4C, 0x41, 0x80,             // 8041 JMP $8041
    ];
    let mut nes = Nes::new(&cart(&program)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (184, "Sunsoft-1"));
    assert_eq!(chr_banks(&nes), [0, 4], "power-on banks");
    for _ in 0..100_000 {
        if nes.cpu.pc == 0x8041 {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, 0x8041, "program did not finish");
    for x in 0..8u16 {
        let found = [nes.bus.peek(0x0300 + x), nes.bus.peek(0x0310 + x)];
        assert_eq!(found, [x as u8, 4 | (x as u8 & 3)], "latch {:#04X}", x * 0x11);
    }
    assert_eq!(chr_banks(&nes), [7, 7]);
}

#[test]
fn the_latch_takes_all_of_6000_7fff_and_nothing_else() {
    let mut nes = Nes::new(&cart(&[])).unwrap();
    for (addr, value, banks) in [(0x6000, 0x75, [5, 7]), (0x7FFF, 0x52, [2, 5]), (0x6A55, 0x46, [6, 4])] {
        nes.bus.write_access(addr, value);
        assert_eq!(chr_banks(&nes), banks, "${addr:04X} = {value:#04X}");
    }
    // D3, D6 and D7 are not connected: the upper bank stays among 4-7 with D6 clear.
    nes.bus.write_access(0x7000, 0x3B);
    assert_eq!(chr_banks(&nes), [3, 7]);
    nes.bus.write_access(0x6000, 0x88);
    assert_eq!(chr_banks(&nes), [0, 4]);
    // Writes outside $6000-$7FFF do not reach it.
    nes.bus.write_access(0x6000, 0x21);
    for addr in [0x4020, 0x5FFF, 0x8000, 0xC000, 0xFFFF] {
        nes.bus.write_access(addr, 0x77);
        assert_eq!(chr_banks(&nes), [1, 6], "${addr:04X}");
    }
}

#[test]
fn there_is_no_prg_ram_whatever_the_header_says() {
    // An iNES 1.0 header with the battery bit: such headers give 8 KiB of PRG-RAM, which would
    // take the latch's writes; and a NES 2.0 header with 8 KiB of PRG-RAM.
    let mut ines = image(32, 8, &[]);
    ines[6] |= 0x02;
    ines[7] &= 0xF0;
    let mut nes2 = image(32, 8, &[]);
    nes2[10] = 0x07;
    for img in [ines, nes2] {
        let cart = Cartridge::from_bytes(&img).unwrap();
        assert_eq!(cart.header.total_prg_ram(), 0x2000);
        let mut nes = Nes::new(&cart).unwrap();
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
        assert!(nes.battery_ram().is_empty(), "nothing for the battery to keep");
        nes.bus.write_access(0x6000, 0x63);
        assert_eq!(chr_banks(&nes), [3, 6], "the write reached the latch");
        // Reads are open bus.
        for addr in [0x6000, 0x7FFF] {
            nes.bus.open_bus = 0x60;
            assert_eq!(nes.bus.read_access(addr), 0x60, "${addr:04X}");
        }
    }
}

#[test]
fn smaller_chr_ignores_the_high_lines() {
    // 16 KiB, as on Atlantis no Nazo and Kantarou: CHR A14 does not reach the ROM, so the
    // upper bank is HH, and only two bits of LLL count.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(32, 4, &[])).unwrap()).unwrap();
    assert_eq!(chr_banks(&nes), [0, 0], "power-on banks");
    for (value, banks) in [(0x34, [0, 3]), (0x16, [2, 1]), (0x67, [3, 2])] {
        nes.bus.write_access(0x6000, value);
        assert_eq!(chr_banks(&nes), banks, "latch {value:#04X}");
    }
    // 8 KiB: one bit each.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(32, 2, &[])).unwrap()).unwrap();
    for (value, banks) in [(0x13, [1, 1]), (0x26, [0, 0]), (0x71, [1, 1])] {
        nes.bus.write_access(0x6000, value);
        assert_eq!(chr_banks(&nes), banks, "latch {value:#04X}");
    }
    // More than the three CHR lines address is not a Sunsoft-1 board.
    let err = Mapper::new(&Cartridge::from_bytes(&image(32, 16, &[])).unwrap()).unwrap_err();
    assert!(err.to_string().contains("mapper 184 CHR"), "64 KiB CHR-ROM: {err}");
}

#[test]
fn prg_rom_is_unbanked_and_16_kib_is_mirrored() {
    let mut img = image(16, 4, &[0xA5, 0x5A]);
    let nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!([nes.bus.peek(0x8000), nes.bus.peek(0x8001)], [0xA5, 0x5A]);
    assert_eq!([nes.bus.peek(0xC000), nes.bus.peek(0xC001)], [0xA5, 0x5A]);
    // Only 16 and 32 KiB of PRG-ROM fit the board.
    img[4] = 4;
    img.splice(16..16, vec![0xEA; 0xC000]);
    let err = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("mapper 184 PRG-ROM"), "64 KiB PRG-ROM: {err}");
}

#[test]
fn save_state_restores_the_latch() {
    let mut nes = Nes::new(&cart(&[])).unwrap();
    nes.bus.write_access(0x6000, 0x25);
    let state = nes.save_state();
    nes.bus.write_access(0x6000, 0x73);
    assert_eq!(chr_banks(&nes), [3, 7]);
    nes.load_state(&state).unwrap();
    assert_eq!(chr_banks(&nes), [5, 6]);
    nes.power_on();
    assert_eq!(chr_banks(&nes), [0, 4]);
}

// ---------------------------------------------------------------------- lazy PPU

/// Everything the program can observe, plus the picture.
fn observable(nes: &Nes) -> (Vec<u8>, Vec<u8>, Vec<u16>, String, u64) {
    let c = &nes.cpu;
    let regs = vec![c.a, c.x, c.y, c.s, c.p, c.pc as u8, (c.pc >> 8) as u8];
    let ram = nes.bus.arena.region_dump(Region::Ram);
    (regs, ram, nes.frame_buffer().to_vec(), format!("{:?}", nes.bus.mapper.snapshot()), nes.cycles())
}

/// With the background on one pattern table and 8x16 sprites on both (so that both banks show),
/// the main loop switches the CHR banks every 12 CPU cycles, at a different dot of every
/// scanline, through mirrors of the latch. The PPU runs lazily and is caught up before each
/// latch write; one stepped dot by dot, and one caught up at every dot, must give the same
/// picture.
#[test]
fn mid_frame_bank_switches_render_like_dot_by_dot() {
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
        // OAM: 64 sprites in a grid, tile = index, so even and odd tiles take both tables.
        0xA2, 0x00,                   // LDX #0
        0x8A, 0x29, 0xF0, 0x8D, 0x04, 0x20, // TXA AND #$F0 STA $2004 ; Y
        0x8A, 0x8D, 0x04, 0x20,       // TXA STA $2004   ; tile
        0xA9, 0x00, 0x8D, 0x04, 0x20, // LDA #0 STA $2004 ; attributes
        0x8A, 0x0A, 0x0A, 0x0A, 0x0A, 0x8D, 0x04, 0x20, // TXA ASL x4 STA $2004 ; X
        0xE8, 0xE0, 0x40, 0xD0, 0xE4, // INX CPX #64 BNE
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0xA9, 0x20, 0x8D, 0x00, 0x20, // 8x16 sprites, background at $0000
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
    let mut dots = Nes::new(&cart).unwrap();
    dots.bus.ppu.fast_path = false;
    let mut lockstep = Nes::new(&cart).unwrap();
    lockstep.bus.set_ppu_lockstep(true);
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
    }
    // The picture used both tables and several banks: not one color.
    let pixels = fast.frame_buffer();
    assert!(pixels.iter().any(|&p| p != pixels[0]), "blank picture");
}
