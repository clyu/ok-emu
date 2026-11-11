//! Mapper 34: which board an image gets, the NINA-001's registers on top of its PRG-RAM and its
//! two 4 KiB CHR banks, BNROM's latch with its bus conflicts, oversize images, save states, and
//! mid-frame CHR bank switches on the NINA-001 with a lazily run PPU.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::Cartridge;
use okfc_core::mapper::{Bnrom, Mapper};

/// NES 2.0 mapper 34 image with submapper `sub`, vertical mirroring, `prg_kib` of PRG-ROM,
/// `chr_banks` 4 KiB banks of CHR-ROM (8 KiB of CHR-RAM if 0) and 8 KiB of PRG-RAM if `ram`.
/// Every 32 KiB PRG bank starts with `program`, the reset target, and ends with a table that
/// holds $00-$EF at $FF00-$FFEF (values to write without bus conflicts), an RTI at $FFF0 for
/// NMI and IRQ, and the bank's number at $FFF1. Each CHR bank holds its number at its first
/// byte, `$80 | bank` at its last and a bank-specific pattern elsewhere.
fn image(sub: u8, prg_kib: usize, chr_banks: usize, ram: bool, program: &[u8]) -> Vec<u8> {
    let chr_ram = if chr_banks == 0 { 0x07 } else { 0 };
    let prg_ram = if ram { 0x07 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg_kib / 16) as u8, (chr_banks / 2) as u8, 0x21, 0x28, sub << 4];
    img.extend_from_slice(&[0, prg_ram, chr_ram, 0, 0, 0, 0]);
    let mut prg = vec![0xEA; prg_kib * 1024];
    for (b, bank) in prg.chunks_mut(0x8000).enumerate() {
        bank[..program.len()].copy_from_slice(program);
        let top = bank.len() - 0x100;
        for n in 0..0xF0 {
            bank[top + n] = n as u8;
        }
        bank[top + 0xF0] = 0x40; // $FFF0 RTI
        bank[top + 0xF1] = b as u8;
        bank[top + 0xFA..].copy_from_slice(&[0xF0, 0xFF, 0x00, 0x80, 0xF0, 0xFF]);
    }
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

/// 64 KiB of PRG-ROM, 64 KiB of CHR-ROM and 8 KiB of PRG-RAM on a NINA-001, as Impossible
/// Mission II has.
fn nina(program: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(1, 64, 16, true, program)).unwrap()
}

/// 128 KiB of PRG-ROM and 8 KiB of CHR-RAM on BNROM, as Mashou has.
fn bnrom(program: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(2, 128, 0, false, program)).unwrap()
}

fn board(nes: &Nes) -> &Bnrom {
    match &nes.bus.mapper {
        Mapper::Bnrom(b) => b,
        other => panic!("{} is not mapper 34's board", other.name()),
    }
}

/// The PRG bank at $8000-$FFFF, as the bank's number at $FFF1 shows it.
fn prg_bank(nes: &Nes) -> u8 {
    let bank = nes.bus.peek(0xFFF1);
    assert_eq!(board(nes).prg_bank(), usize::from(bank), "the board's bank");
    bank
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

/// Run until the CPU reaches `pc`.
fn run_to(nes: &mut Nes, pc: u16) {
    for _ in 0..100_000 {
        if nes.cpu.pc == pc {
            return;
        }
        nes.step();
    }
    panic!("program did not reach ${pc:04X}");
}

// ---------------------------------------------------------------------- which board

#[test]
fn the_submapper_or_the_chr_size_chooses_the_board() {
    let board_of = |img: &[u8]| Mapper::new(&Cartridge::from_bytes(img).unwrap()).map(|m| m.name());
    // Submapper 0, as in every iNES 1.0 image: more than 8 KiB of CHR-ROM is a NINA-001.
    assert_eq!(board_of(&image(0, 128, 0, false, &[])).unwrap(), "BNROM", "CHR-RAM");
    assert_eq!(board_of(&image(0, 128, 2, false, &[])).unwrap(), "BNROM", "8 KiB CHR-ROM");
    assert_eq!(board_of(&image(0, 64, 4, true, &[])).unwrap(), "NINA-001", "16 KiB CHR-ROM");
    let mut ines = image(0, 64, 16, false, &[]);
    ines[7] &= 0xF0;
    ines[8] = 0;
    assert_eq!(board_of(&ines).unwrap(), "NINA-001", "iNES 1.0, 64 KiB CHR-ROM");
    // A submapper that NES 2.0 does not define says nothing either.
    assert_eq!(board_of(&image(3, 64, 16, true, &[])).unwrap(), "NINA-001", "submapper 3");
    // Submappers 1 and 2 name the board, whatever the CHR size.
    assert_eq!(board_of(&image(1, 64, 2, true, &[])).unwrap(), "NINA-001", "submapper 1, 8 KiB CHR");
    let err = board_of(&image(2, 64, 4, false, &[])).unwrap_err();
    assert!(err.to_string().contains("BNROM CHR must be 8 KiB"), "submapper 2, 16 KiB CHR: {err}");
    // 32 KiB banks of a power-of-two image.
    let mut odd = image(2, 32, 0, false, &[]);
    odd[4] = 3;
    odd.splice(16..16, vec![0xEA; 0x4000]);
    let err = board_of(&odd).unwrap_err();
    assert!(err.to_string().contains("mapper 34 PRG-ROM"), "48 KiB PRG-ROM: {err}");
}

// ---------------------------------------------------------------------- NINA-001

#[test]
fn nina_registers_sit_on_top_of_the_prg_ram() {
    let mut nes = Nes::new(&nina(&[])).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (34, "NINA-001"));
    assert_eq!((prg_bank(&nes), chr_banks(&nes)), (0, [0, 1]), "power-on banks");
    // Bits above the ones the image needs are dropped from the banks, but the RAM keeps them.
    for (addr, value) in [(0x7FFE, 0x25), (0x7FFF, 0x8C), (0x7FFD, 0x81)] {
        nes.bus.write_access(addr, value);
    }
    assert_eq!((prg_bank(&nes), chr_banks(&nes)), (1, [5, 12]));
    for (addr, value) in [(0x7FFD, 0x81), (0x7FFE, 0x25), (0x7FFF, 0x8C)] {
        assert_eq!(nes.bus.read_access(addr), value, "${addr:04X} reads back the RAM");
        assert_eq!(nes.bus.arena.region_read(Region::PrgRam, usize::from(addr) - 0x6000), value);
    }
    // $7FFC and the rest of the registers' 2 KiB page are only RAM, and so are the other
    // pages: the registers are fully decoded. Nothing outside $6000-$7FFF reaches them.
    for (addr, value) in [(0x7FFC, 0x3A), (0x7800, 0x11), (0x7FFB, 0x42), (0x77FD, 0x00), (0x6FFE, 0x03)] {
        nes.bus.write_access(addr, value);
        assert_eq!(nes.bus.read_access(addr), value, "${addr:04X} is RAM");
    }
    for addr in [0x5FFD, 0x5FFE, 0xFFFD, 0xFFFE, 0xFFFF] {
        nes.bus.write_access(addr, 0x00);
    }
    assert_eq!((prg_bank(&nes), chr_banks(&nes)), (1, [5, 12]), "after writes that are not to the registers");
}

#[test]
fn nina_program_switches_banks_from_ram_and_reads_chr() {
    // The program copies a routine to $7000 and calls it: it switches to PRG bank 1, reads
    // that bank's number and $7FFD, and switches back, as Impossible Mission II does from its
    // RAM. Then it switches the CHR banks and reads PPU $0000 and $1000 through $2007.
    #[rustfmt::skip]
    let routine = [
        0xA9, 0x01, 0x8D, 0xFD, 0x7F, // 7000 LDA #$01 / STA $7FFD
        0xAD, 0xF1, 0xFF,             // 7005 LDA $FFF1
        0x8D, 0x00, 0x03,             // 7008 STA $0300
        0xAD, 0xFD, 0x7F,             // 700B LDA $7FFD
        0x8D, 0x01, 0x03,             // 700E STA $0301
        0xA9, 0x00, 0x8D, 0xFD, 0x7F, // 7011 LDA #$00 / STA $7FFD
        0xAD, 0xF1, 0xFF,             // 7016 LDA $FFF1
        0x8D, 0x02, 0x03,             // 7019 STA $0302
        0x60,                         // 701C RTS
    ];
    #[rustfmt::skip]
    let mut program = vec![
        0xA2, routine.len() as u8 - 1, // 8000 LDX #len-1
        0xBD, 0x20, 0x80,             // 8002 LDA $8020,X
        0x9D, 0x00, 0x70,             // 8005 STA $7000,X
        0xCA, 0x10, 0xF7,             // 8008 DEX / BPL $8002
        0x20, 0x00, 0x70,             // 800B JSR $7000
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 800E BIT $2002 / BPL $800E
        0x2C, 0x02, 0x20, 0x10, 0xFB, // 8013 BIT $2002 / BPL $8013
        0xA9, 0x07, 0x8D, 0xFE, 0x7F, // 8018 LDA #$07 / STA $7FFE
        0x4C, 0x40, 0x80,             // 801D JMP $8040
    ];
    program.extend_from_slice(&routine);
    program.resize(0x40, 0xEA);
    #[rustfmt::skip]
    program.extend_from_slice(&[
        0xA9, 0x8B, 0x8D, 0xFF, 0x7F, // 8040 LDA #$8B / STA $7FFF
        0xA9, 0x00,                   // 8045 LDA #$00
        0x8D, 0x06, 0x20,             // 8047 STA $2006
        0x8D, 0x06, 0x20,             // 804A STA $2006     ; PPU address $0000
        0xAD, 0x07, 0x20,             // 804D LDA $2007     ; fills the read buffer
        0xAD, 0x07, 0x20,             // 8050 LDA $2007
        0x8D, 0x10, 0x03,             // 8053 STA $0310
        0xA9, 0x10, 0x8D, 0x06, 0x20, // 8056 LDA #$10 / STA $2006
        0xA9, 0x00, 0x8D, 0x06, 0x20, // 805B LDA #$00 / STA $2006 ; PPU address $1000
        0xAD, 0x07, 0x20,             // 8060 LDA $2007
        0xAD, 0x07, 0x20,             // 8063 LDA $2007
        0x8D, 0x11, 0x03,             // 8066 STA $0311
        0x4C, 0x69, 0x80,             // 8069 JMP $8069
    ]);
    let mut nes = Nes::new(&nina(&program)).unwrap();
    run_to(&mut nes, 0x8069);
    let found: Vec<u8> = [0x0300, 0x0301, 0x0302, 0x0310, 0x0311].iter().map(|&a| nes.bus.peek(a)).collect();
    assert_eq!(found, [1, 1, 0, 7, 11], "bank 1, $7FFD, bank 0, CHR at $0000 and $1000");
    assert_eq!((prg_bank(&nes), chr_banks(&nes)), (0, [7, 11]));
}

#[test]
fn nina_without_prg_ram_keeps_its_registers() {
    // A NES 2.0 header without PRG-RAM: the writes still reach the registers, and reads there
    // are open bus.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(1, 64, 16, false, &[])).unwrap()).unwrap();
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
    for (addr, value) in [(0x7FFD, 0x01), (0x7FFE, 0x03), (0x7FFF, 0x0E)] {
        nes.bus.write_access(addr, value);
    }
    assert_eq!((prg_bank(&nes), chr_banks(&nes)), (1, [3, 14]));
    for addr in [0x6000, 0x7FFD, 0x7FFF] {
        nes.bus.open_bus = 0x7F;
        assert_eq!(nes.bus.read_access(addr), 0x7F, "${addr:04X}");
    }
}

#[test]
fn nina_oversize_images_use_more_bank_bits() {
    // 256 KiB of PRG-ROM and 256 KiB of CHR-ROM: 3 and 6 bits.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(1, 256, 64, true, &[])).unwrap()).unwrap();
    for (addr, value) in [(0x7FFD, 0x0D), (0x7FFE, 0x2A), (0x7FFF, 0xFF)] {
        nes.bus.write_access(addr, value);
    }
    assert_eq!((prg_bank(&nes), chr_banks(&nes)), (5, [42, 63]));
    // A 16 KiB image is mirrored, and the bank register has nothing to switch.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(1, 16, 2, true, &[0xA5])).unwrap()).unwrap();
    nes.bus.write_access(0x7FFD, 0x01);
    assert_eq!([nes.bus.peek(0x8000), nes.bus.peek(0xC000), prg_bank(&nes)], [0xA5, 0xA5, 0]);
}

// ---------------------------------------------------------------------- BNROM

#[test]
fn bnrom_latch_has_and_type_bus_conflicts() {
    let mut nes = Nes::new(&bnrom(&[])).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (34, "BNROM"));
    assert_eq!(prg_bank(&nes), 0, "power-on bank");
    // The table at $FF00 holds each value: no conflict.
    for bank in [3, 1, 2, 0] {
        nes.bus.write_access(0xFF00 + bank, bank as u8);
        assert_eq!(prg_bank(&nes), bank as u8, "${:04X}", 0xFF00 + bank);
    }
    // The ROM byte is ANDed in: 3 at $FF01 latches 1, $FF at $FF02 latches 2, and $EA, a NOP of
    // the program, with 3 latches 2.
    for (addr, value, bank) in [(0xFF01, 0x03, 1), (0xFF02, 0xFF, 2), (0x8000, 0x03, 2)] {
        nes.bus.write_access(addr, value);
        assert_eq!(prg_bank(&nes), bank, "${addr:04X} = {value:#04X}");
    }
    // Bits 2-7 are not for 128 KiB, and $6000-$7FFF (without PRG-RAM) is not the latch.
    nes.bus.write_access(0xFF07, 0x07);
    assert_eq!(prg_bank(&nes), 3);
    for addr in [0x6000, 0x7FFD, 0x7FFE, 0x7FFF] {
        nes.bus.write_access(addr, 0x01);
    }
    assert_eq!(prg_bank(&nes), 3, "after writes to $6000-$7FFF");
    assert_eq!(board(&nes).chr_banks(), [0, 1]);
}

#[test]
fn bnrom_chr_ram_is_unbanked() {
    let mut nes = Nes::new(&bnrom(&[])).unwrap();
    for (addr, value) in [(0x0000, 0x12), (0x0FFF, 0x34), (0x1000, 0x56), (0x1FFF, 0x78)] {
        nes.bus.mapper.ppu_write(addr, value);
    }
    nes.bus.write_access(0xFF02, 0x02);
    let mapper = &nes.bus.mapper;
    let view = mapper.chr_view();
    for (addr, value) in [(0x0000, 0x12), (0x0FFF, 0x34), (0x1000, 0x56), (0x1FFF, 0x78)] {
        assert_eq!((mapper.ppu_peek(addr), view.read(addr)), (value, value), "${addr:04X}");
        assert_eq!(mapper.chr_peek(usize::from(addr)), value, "CHR-RAM offset {addr:#06X}");
    }
}

#[test]
fn bnrom_oversize_images_use_more_latch_bits() {
    // 512 KiB: four bits, written through the table to avoid conflicts.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(2, 512, 0, false, &[])).unwrap()).unwrap();
    for (addr, bank) in [(0xFF0D, 13), (0xFF1E, 14), (0xFF09, 9)] {
        nes.bus.write_access(addr, addr as u8);
        assert_eq!(prg_bank(&nes), bank, "${addr:04X}");
    }
    // A 16 KiB image is mirrored.
    let nes = Nes::new(&Cartridge::from_bytes(&image(2, 16, 0, false, &[0xA5])).unwrap()).unwrap();
    assert_eq!([nes.bus.peek(0x8000), nes.bus.peek(0xC000)], [0xA5, 0xA5]);
}

// ---------------------------------------------------------------------- save states

#[test]
fn save_state_restores_the_banks_and_the_ram() {
    let mut nes = Nes::new(&nina(&[])).unwrap();
    for (addr, value) in [(0x7FFD, 0x01), (0x7FFE, 0x09), (0x7FFF, 0x04), (0x7FFC, 0x5A)] {
        nes.bus.write_access(addr, value);
    }
    let state = nes.save_state();
    for (addr, value) in [(0x7FFD, 0x00), (0x7FFE, 0x02), (0x7FFF, 0x03), (0x7FFC, 0x00)] {
        nes.bus.write_access(addr, value);
    }
    nes.load_state(&state).unwrap();
    assert_eq!((prg_bank(&nes), chr_banks(&nes)), (1, [9, 4]));
    assert_eq!([0x7FFC, 0x7FFD].map(|a| nes.bus.read_access(a)), [0x5A, 0x01]);
    // The registers' page is still read-only for the fast path after the load: writes reach
    // the board.
    nes.bus.write_access(0x7FFE, 0x0B);
    assert_eq!(chr_banks(&nes), [11, 4]);
    nes.power_on();
    assert_eq!((prg_bank(&nes), chr_banks(&nes)), (0, [0, 1]));

    let mut nes = Nes::new(&bnrom(&[])).unwrap();
    nes.bus.write_access(0xFF02, 0x02);
    nes.bus.mapper.ppu_write(0x1234, 0x99);
    let state = nes.save_state();
    nes.bus.write_access(0xFF01, 0x01);
    nes.bus.mapper.ppu_write(0x1234, 0x00);
    nes.load_state(&state).unwrap();
    assert_eq!((prg_bank(&nes), nes.bus.mapper.ppu_peek(0x1234)), (2, 0x99));
    // A NINA-001 state does not fit BNROM.
    let mut nina = Nes::new(&nina(&[])).unwrap();
    nina.bus.write_access(0x7FFE, 0x05);
    assert!(nes.bus.mapper.restore(&nina.bus.mapper.snapshot()).is_err());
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
/// the main loop switches the NINA-001's CHR banks every few CPU cycles, at a different dot of
/// every scanline, through a static and an indexed store. The PPU runs lazily and is caught up
/// before each register write; one stepped dot by dot, and one caught up at every dot, must
/// give the same picture.
#[test]
fn mid_frame_chr_switches_render_like_dot_by_dot() {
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
        0xA0, 0x01,                   // LDY #1
    ]);
    let main = 0x8000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0x8A,                         // TXA
        0x8D, 0xFE, 0x7F,             // STA $7FFE       ; bank X at $0000
        0x49, 0x05,                   // EOR #$05
        0x99, 0xFE, 0x7F,             // STA $7FFE,Y     ; bank X ^ 5 at $1000
        0xE8,                         // INX
        0x4C, main as u8, (main >> 8) as u8, // JMP main
    ]);
    let cart = nina(&code);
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
