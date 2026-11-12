//! Mapper 1 (MMC1): the serial port (including writes on consecutive cycles), PRG and CHR
//! modes, mirroring, PRG-RAM, the large-board variants (SUROM, SOROM, SXROM, SZROM), save
//! states, and mid-frame register writes with a lazily run PPU. Mapper 155 (MMC1A): $E000 bit
//! 4.

use std::path::{Path, PathBuf};

use okfc_core::Nes;
use okfc_core::arena::{Access, Region};
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::Mapper;
use okfc_core::system::RomPatch;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Address of the idle loop at the end of every PRG bank.
const IDLE: u16 = 0xFFF0;

/// NES 2.0 MMC1 image. Every 16 KiB PRG bank starts with its number and ends with an idle loop
/// and vectors (so any bank can sit at $C000). `chr_banks` 4 KiB CHR-ROM banks hold their
/// number in the first row of every tile and a pattern elsewhere; 0 gives 8 KiB of CHR-RAM.
/// `program` is placed at $E000 of the last bank.
fn image(prg_banks: usize, chr_banks: usize, prg_ram: usize, submapper: u8, program: &[u8]) -> Vec<u8> {
    let nibble = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let chr_ram = if chr_banks == 0 { 0x07 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_banks as u8, (chr_banks / 2) as u8, 0x10, 0x08];
    img.extend_from_slice(&[submapper << 4, 0, nibble(prg_ram), chr_ram, 0, 0, 0, 0]);
    for b in 0..prg_banks {
        let mut bank = vec![0xEA; 0x4000];
        bank[0] = b as u8;
        if b == prg_banks - 1 {
            bank[0x2000..0x2000 + program.len()].copy_from_slice(program);
        }
        // $FFF0: JMP $FFF0; $FFF3: RTI. NMI and IRQ -> RTI, reset -> the idle loop.
        bank[0x3FF0..0x3FF4].copy_from_slice(&[0x4C, 0xF0, 0xFF, 0x40]);
        bank[0x3FFA..].copy_from_slice(&[0xF3, 0xFF, 0xF0, 0xFF, 0xF3, 0xFF]);
        img.extend(bank);
    }
    img.extend((0..chr_banks * 0x1000).map(|i| {
        let bank = (i / 0x1000) as u32;
        if i % 16 == 0 { bank as u8 } else { (i as u32).wrapping_mul(37) as u8 ^ (bank * 11) as u8 }
    }));
    img
}

fn cart(prg_banks: usize, chr_banks: usize, prg_ram: usize, submapper: u8) -> Cartridge {
    Cartridge::from_bytes(&image(prg_banks, chr_banks, prg_ram, submapper, &[])).unwrap()
}

/// 128 KiB PRG, 128 KiB CHR-ROM, 8 KiB PRG-RAM (SKROM).
fn skrom() -> Nes {
    Nes::new(&cart(8, 32, 0x2000, 0)).unwrap()
}

/// Load a register through the serial port: five writes, LSB first.
fn load(nes: &mut Nes, addr: u16, value: u8) {
    for i in 0..5 {
        nes.bus.write_access(addr, (value >> i) & 1);
    }
}

fn mmc1(nes: &Nes) -> &okfc_core::mapper::Mmc1 {
    match &nes.bus.mapper {
        Mapper::Mmc1(m) => m,
        m => panic!("not an MMC1: {}", m.name()),
    }
}

/// PRG banks shown at $8000 and $C000.
fn prg_windows(nes: &Nes) -> [u8; 2] {
    [nes.bus.peek(0x8000), nes.bus.peek(0xC000)]
}

/// CHR banks shown at PPU $0000 and $1000.
fn chr_windows(nes: &Nes) -> [u8; 2] {
    [nes.bus.mapper.ppu_peek(0x0000), nes.bus.mapper.ppu_peek(0x1000)]
}

#[test]
fn prg_modes() {
    let mut nes = skrom();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (1, "MMC1"));
    // Power-on: mode 3, bank 0 at $8000, last bank fixed at $C000.
    assert_eq!(prg_windows(&nes), [0, 7]);
    load(&mut nes, 0xE000, 5);
    assert_eq!(prg_windows(&nes), [5, 7]);
    // Mode 2: first bank fixed at $8000, switchable bank at $C000.
    load(&mut nes, 0x8000, 0x08);
    assert_eq!(prg_windows(&nes), [0, 5]);
    // Modes 0 and 1: 32 KiB, low bit ignored.
    load(&mut nes, 0x8000, 0x04);
    assert_eq!(prg_windows(&nes), [4, 5]);
    load(&mut nes, 0xE000, 2);
    assert_eq!(prg_windows(&nes), [2, 3]);
    // Bank numbers wrap at the ROM size.
    load(&mut nes, 0x8000, 0x0C);
    load(&mut nes, 0xE000, 13);
    assert_eq!(prg_windows(&nes), [5, 7]);
    assert_eq!(nes.bus.read_access(0x8000), 5, "fastmem view follows");
}

#[test]
fn serial_port_resets_and_register_selection() {
    let mut nes = skrom();
    load(&mut nes, 0x8000, 0x10 | 0x08 | 0x02);
    // Two bits in, then a reset: the shift register starts over and PRG mode 3 comes back,
    // while CHR mode and mirroring stay.
    nes.bus.write_access(0xE000, 1);
    nes.bus.write_access(0xE000, 1);
    assert_eq!(mmc1(&nes).state().shift_count, 2);
    nes.bus.write_access(0xFFFF, 0x80);
    assert_eq!(mmc1(&nes).state().shift_count, 0);
    assert_eq!(mmc1(&nes).state().control, 0x1E);
    assert_eq!(prg_windows(&nes), [0, 7]);
    // Only the address of the fifth write matters, and only its bits 14-13.
    for (i, addr) in [0x8765, 0xFACE, 0xBA11, 0xAD2E, 0xEAD5].into_iter().enumerate() {
        nes.bus.write_access(addr, (6 >> i) & 1);
    }
    assert_eq!(prg_windows(&nes), [6, 7]);
    // Bits other than 0 and 7 are ignored.
    for i in 0..5 {
        nes.bus.write_access(0xE000, 0x7E | ((3 >> i) & 1));
    }
    assert_eq!(prg_windows(&nes), [3, 7]);
}

#[test]
fn chr_modes() {
    let mut nes = skrom();
    load(&mut nes, 0xA000, 5);
    load(&mut nes, 0xC000, 9);
    // 8 KiB mode: $A000 with the low bit ignored, $C000 unused.
    assert_eq!(chr_windows(&nes), [4, 5]);
    load(&mut nes, 0x8000, 0x1C);
    assert_eq!(chr_windows(&nes), [5, 9]);
    // Bank numbers wrap at the CHR size (32 banks of 4 KiB).
    load(&mut nes, 0xC000, 31);
    assert_eq!(chr_windows(&nes), [5, 31]);
    // CHR-RAM boards (8 KiB) use bit 0 only.
    let mut ram = Nes::new(&cart(8, 0, 0x2000, 0)).unwrap();
    load(&mut ram, 0x8000, 0x1C);
    load(&mut ram, 0xA000, 3);
    ram.bus.mapper.ppu_write(0x0010, 0xAB);
    assert_eq!(ram.bus.mapper.chr_peek(0x1010), 0xAB);
}

/// The view used by the batched renderer reads the same bytes as `ppu_read`.
fn assert_chr_view_matches(nes: &Nes, what: &str) {
    let view = nes.bus.mapper.chr_view();
    for addr in 0..0x2000u16 {
        assert_eq!(view.read(addr), nes.bus.mapper.ppu_peek(addr), "{what}: ${addr:04X}");
    }
}

#[test]
fn chr_view_follows_the_banks() {
    let mut nes = skrom();
    for control in [0x0C, 0x1C] {
        load(&mut nes, 0x8000, control);
        for (a, c) in [(0, 0), (5, 9), (31, 2), (12, 31)] {
            load(&mut nes, 0xA000, a);
            load(&mut nes, 0xC000, c);
            assert_chr_view_matches(&nes, &format!("control {control:02X}, banks {a}/{c}"));
        }
    }
    let mut ram = Nes::new(&cart(8, 0, 0x2000, 0)).unwrap();
    load(&mut ram, 0x8000, 0x1C);
    load(&mut ram, 0xA000, 1);
    assert_chr_view_matches(&ram, "CHR-RAM, 4 KiB mode");
}

#[test]
fn mirroring() {
    let mut nes = skrom();
    let modes = [Mirroring::SingleScreenLow, Mirroring::SingleScreenHigh, Mirroring::Vertical, Mirroring::Horizontal];
    for (bits, want) in modes.into_iter().enumerate() {
        load(&mut nes, 0x8000, 0x0C | bits as u8);
        assert_eq!(nes.bus.mapper.mirroring(), want);
    }
}

#[test]
fn prg_ram_disable() {
    let mut nes = skrom();
    assert_eq!(nes.bus.arena.access(0x6000), Access::ReadWrite);
    nes.bus.write_access(0x6123, 0x55);
    assert_eq!(nes.bus.read_access(0x6123), 0x55);
    // $E000 bit 4: disabled, open bus for the CPU, writes dropped, contents kept.
    load(&mut nes, 0xE000, 0x10);
    assert_eq!(nes.bus.arena.access(0x7FFF), Access::None);
    nes.bus.open_bus = 0x5A;
    assert_eq!(nes.bus.read_access(0x6123), 0x5A);
    nes.bus.write_access(0x6123, 0x66);
    assert_eq!(nes.bus.peek(0x6123), 0x55);
    load(&mut nes, 0xE000, 0);
    assert_eq!(nes.bus.read_access(0x6123), 0x55);
}

#[test]
fn surom_outer_prg_bank() {
    // 512 KiB PRG: $A000 bit 4 selects the 256 KiB half, fixed bank included.
    let mut nes = Nes::new(&cart(32, 0, 0x2000, 0)).unwrap();
    assert_eq!(prg_windows(&nes), [0, 15]);
    load(&mut nes, 0xA000, 0x10);
    assert_eq!(prg_windows(&nes), [16, 31]);
    load(&mut nes, 0xE000, 3);
    assert_eq!(prg_windows(&nes), [19, 31]);
    load(&mut nes, 0x8000, 0x00);
    assert_eq!(prg_windows(&nes), [18, 19]);
    load(&mut nes, 0xA000, 0x00);
    assert_eq!(prg_windows(&nes), [2, 3]);
}

/// Write a marker into every PRG-RAM bank selected by `$A000 = bank << shift`, then check
/// that each one kept its own.
fn check_ram_banks(nes: &mut Nes, banks: u8, shift: u8) {
    for b in 0..banks {
        load(nes, 0xA000, b << shift);
        assert_eq!(mmc1(nes).prg_ram_bank(), usize::from(b));
        nes.bus.write_access(0x6000, 0xA0 + b);
        nes.bus.write_access(0x7FFF, 0xB0 + b);
    }
    for b in 0..banks {
        load(nes, 0xA000, b << shift);
        assert_eq!((nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)), (0xA0 + b, 0xB0 + b));
    }
    let ram = nes.bus.arena.region_dump(Region::PrgRam);
    assert_eq!(ram.len(), usize::from(banks) * 0x2000);
}

#[test]
fn prg_ram_banking_on_large_boards() {
    // SOROM: 16 KiB, bit 3.
    check_ram_banks(&mut Nes::new(&cart(16, 0, 0x4000, 0)).unwrap(), 2, 3);
    // SZROM: 16 KiB with 16 KiB or more of CHR-ROM, bit 4.
    check_ram_banks(&mut Nes::new(&cart(16, 16, 0x4000, 0)).unwrap(), 2, 4);
    // SXROM: 32 KiB, bits 2-3, plus the SUROM outer PRG bank.
    let mut sx = Nes::new(&cart(32, 0, 0x8000, 0)).unwrap();
    check_ram_banks(&mut sx, 4, 2);
    load(&mut sx, 0xA000, 0x1C);
    assert_eq!((prg_windows(&sx), mmc1(&sx).prg_ram_bank()), ([16, 31], 3));
    // 8 KiB boards ignore the CHR bits for PRG-RAM.
    let mut sk = skrom();
    load(&mut sk, 0xA000, 0x1F);
    assert_eq!(mmc1(&sk).prg_ram_bank(), 0);
}

/// An MMC1 console with `ram` bytes of volatile PRG-RAM and `nvram` bytes of battery-backed
/// PRG-RAM (NES 2.0 header).
fn battery_board(prg_banks: usize, chr_banks: usize, ram: usize, nvram: usize) -> Nes {
    let nibble = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let mut img = image(prg_banks, chr_banks, 0, 0, &[]);
    img[6] |= 0x02;
    img[10] = (nibble(nvram) << 4) | nibble(ram);
    Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap()
}

#[test]
fn battery_ram_is_the_battery_backed_chip() {
    // SKROM with a battery: all 8 KiB.
    let mut sk = battery_board(8, 32, 0, 0x2000);
    sk.bus.write_access(0x6000, 0x11);
    sk.bus.write_access(0x7FFF, 0x22);
    let ram = sk.battery_ram();
    assert_eq!((ram.len(), ram[0], ram[0x1FFF]), (0x2000, 0x11, 0x22));
    // A cold boot keeps it (that is what the battery is for).
    sk.power_on();
    assert_eq!(sk.battery_ram(), ram);

    // SOROM (bit 3) and SZROM (bit 4): the battery backs only the second chip, bank 1.
    for (mut nes, shift) in [(battery_board(16, 0, 0x2000, 0x2000), 3), (battery_board(16, 16, 0x2000, 0x2000), 4)] {
        for bank in 0..2 {
            load(&mut nes, 0xA000, bank << shift);
            nes.bus.write_access(0x6000, 0xA0 + bank);
        }
        let ram = nes.battery_ram();
        assert_eq!((ram.len(), ram[0]), (0x2000, 0xA1), "bank select bit {shift}");
    }

    // SXROM: all 32 KiB.
    let mut sx = battery_board(32, 0, 0, 0x8000);
    load(&mut sx, 0xA000, 3 << 2);
    sx.bus.write_access(0x7FFF, 0x33);
    let ram = sx.battery_ram();
    assert_eq!((ram.len(), ram[0x7FFF]), (0x8000, 0x33));

    // No battery, nothing to keep.
    assert!(skrom().battery_ram().is_empty());
}

#[test]
fn cold_boot_clears_the_ram_the_battery_does_not_keep() {
    // SKROM without a battery: the whole chip forgets.
    let mut sk = skrom();
    sk.bus.write_access(0x6000, 0x11);
    sk.bus.write_access(0x7FFF, 0x22);
    sk.power_on();
    assert_eq!((sk.bus.read_access(0x6000), sk.bus.read_access(0x7FFF)), (0, 0));

    // SOROM: bank 0 is the volatile chip, bank 1 the battery-backed one.
    let mut so = battery_board(16, 0, 0x2000, 0x2000);
    for bank in 0..2 {
        load(&mut so, 0xA000, bank << 3);
        so.bus.write_access(0x6000, 0xA0 + bank);
    }
    so.power_on();
    let got = [0, 1].map(|bank| {
        load(&mut so, 0xA000, bank << 3);
        so.bus.read_access(0x6000)
    });
    assert_eq!(got, [0, 0xA1]);
}

#[test]
fn load_battery_ram() {
    let mut nes = battery_board(16, 0, 0x2000, 0x2000);
    nes.load_battery_ram(&[1, 2, 3]);
    load(&mut nes, 0xA000, 0x08);
    let got: Vec<u8> = (0..4).map(|i| nes.bus.read_access(0x6000 + i)).collect();
    assert_eq!(got, [1, 2, 3, 0], "a short file fills the start of the RAM");
    load(&mut nes, 0xA000, 0);
    assert_eq!(nes.bus.read_access(0x6000), 0, "the volatile chip is left alone");
    // Bytes past the battery RAM are ignored.
    nes.load_battery_ram(&vec![0x44; 0x3000]);
    assert_eq!(nes.battery_ram(), vec![0x44; 0x2000]);
    assert_eq!(nes.bus.peek(0x6000), 0);
}

#[test]
fn submapper_5_has_unbanked_prg() {
    let mut nes = Nes::new(&cart(2, 32, 0, 5)).unwrap();
    assert_eq!(prg_windows(&nes), [0, 1]);
    load(&mut nes, 0xE000, 1);
    load(&mut nes, 0x8000, 0x08);
    assert_eq!(prg_windows(&nes), [0, 1]);
    // The other registers still work.
    load(&mut nes, 0xA000, 6);
    assert_eq!(chr_windows(&nes), [6, 7]);
}

#[test]
fn unsupported_boards_are_rejected() {
    // The deprecated 1-4, and boards okfc lacks.
    for sub in [1, 2, 3, 4, 6, 7] {
        assert!(Mapper::new(&cart(8, 32, 0x2000, sub)).is_err(), "submapper {sub}");
    }
    assert!(Mapper::new(&cart(64, 0, 0x2000, 0)).is_err(), "1 MiB PRG");
    assert!(Mapper::new(&cart(4, 0, 0x2000, 5)).is_err(), "submapper 5 with 64 KiB PRG");
    assert!(Mapper::new(&cart(8, 0, 0x10000, 0)).is_err(), "64 KiB PRG-RAM");
}

/// [`cart`] with mapper 155 (MMC1A) in the header.
fn mmc1a_cart(prg_banks: usize, chr_banks: usize, prg_ram: usize, submapper: u8) -> Cartridge {
    let mut img = image(prg_banks, chr_banks, prg_ram, submapper, &[]);
    // 155 = $9B: the low nibble goes in byte 6, the high one in byte 7.
    img[6] = (img[6] & 0x0F) | 0xB0;
    img[7] = (img[7] & 0x0F) | 0x90;
    Cartridge::from_bytes(&img).unwrap()
}

#[test]
fn mmc1a_keeps_prg_ram_enabled() {
    let mut nes = Nes::new(&mmc1a_cart(8, 32, 0x2000, 0)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (155, "MMC1A"));
    nes.bus.write_access(0x6123, 0x55);
    load(&mut nes, 0xE000, 0x13);
    assert!(mmc1(&nes).prg_ram_enabled());
    assert_eq!(nes.bus.arena.access(0x7FFF), Access::ReadWrite);
    nes.bus.write_access(0x6124, 0x66);
    assert_eq!((nes.bus.read_access(0x6123), nes.bus.read_access(0x6124)), (0x55, 0x66));
    // With 128 KiB of PRG-ROM there is no A17 for bit 3 to drive.
    assert_eq!(prg_windows(&nes), [3, 7]);
    let state = nes.save_state();
    nes.power_on();
    nes.load_state(&state).unwrap();
    assert_eq!((nes.bus.arena.access(0x6000), nes.bus.read_access(0x6124)), (Access::ReadWrite, 0x66));
    // Only submappers 0 and 5 name MMC1A boards.
    for sub in [1, 2, 3, 4, 6, 7] {
        assert!(Mapper::new(&mmc1a_cart(8, 32, 0x2000, sub)).is_err(), "submapper {sub}");
    }
}

#[test]
fn mmc1a_bit_4_routes_bit_3_to_a17() {
    let mut nes = Nes::new(&mmc1a_cart(16, 0, 0x2000, 0)).unwrap();
    // Bit 4 clear: the fixed-bank logic sets A17 too, as on the MMC1B.
    load(&mut nes, 0xE000, 0x02);
    assert_eq!(prg_windows(&nes), [2, 15]);
    // Bit 4 set: bit 3 gives the fixed bank its A17.
    load(&mut nes, 0xE000, 0x12);
    assert_eq!(prg_windows(&nes), [2, 7]);
    load(&mut nes, 0xE000, 0x1A);
    assert_eq!(prg_windows(&nes), [10, 15]);
    // Mode 2: the bank fixed at $8000 is 0 or 8.
    load(&mut nes, 0x8000, 0x08);
    assert_eq!(prg_windows(&nes), [8, 10]);
    load(&mut nes, 0xE000, 0x13);
    assert_eq!(prg_windows(&nes), [0, 3]);
    load(&mut nes, 0xE000, 0x0B);
    assert_eq!(prg_windows(&nes), [0, 11]);
    // 32 KiB mode: bit 3 is in the bank number anyway.
    load(&mut nes, 0x8000, 0x00);
    load(&mut nes, 0xE000, 0x1B);
    assert_eq!(prg_windows(&nes), [10, 11]);
    // The SUROM outer bank still sets A18.
    let mut su = Nes::new(&mmc1a_cart(32, 0, 0x2000, 0)).unwrap();
    load(&mut su, 0xA000, 0x10);
    load(&mut su, 0xE000, 0x12);
    assert_eq!(prg_windows(&su), [18, 23]);
    // The MMC1B never bypasses the fixed bank.
    let mut b = Nes::new(&cart(16, 0, 0x2000, 0)).unwrap();
    load(&mut b, 0xE000, 0x12);
    assert_eq!(prg_windows(&b), [2, 15]);
}

/// Run the CPU from `pc` until it reaches the idle loop.
fn run_to_idle(nes: &mut Nes, pc: u16) {
    nes.cpu.pc = pc;
    for _ in 0..1000 {
        if nes.cpu.pc == IDLE {
            return;
        }
        nes.step();
    }
    panic!("program did not finish");
}

/// The serial port ignores a data write right after another write: the second write of a
/// read-modify-write instruction. Resets are never ignored.
#[test]
fn read_modify_write_instructions() {
    let program = [
        0x38, // E000 SEC
        0xA2, 0x00, // E001 LDX #0
        0xEE, 0x00, 0xE1, // E003 INC $E100 ($FF: reset, then $00 ignored)
        0x4C, 0xF0, 0xFF, // E006 JMP $FFF0
        0xEE, 0x01, 0xE1, // E009 INC $E101 ($00: one bit in, then $01 ignored)
        0x4C, 0xF0, 0xFF, // E00C JMP $FFF0
        0x7F, 0x02, 0xE1, // E00F RRA $E102,X ($01: one bit in, then $80 resets)
        0x4C, 0xF0, 0xFF, // E012 JMP $FFF0
        0x8D, 0x00, 0xE0, // E015 STA $E000 (two separate writes both count)
        0x8D, 0x00, 0xE0, // E018 STA $E000
        0x4C, 0xF0, 0xFF, // E01B JMP $FFF0
    ];
    let mut prg = program.to_vec();
    prg.resize(0x100, 0xEA);
    prg.extend_from_slice(&[0xFF, 0x00, 0x01]);
    let cart = Cartridge::from_bytes(&image(8, 32, 0x2000, 0, &prg)).unwrap();
    let mut nes = Nes::new(&cart).unwrap();
    let state = |nes: &Nes| (mmc1(nes).state().shift_count, mmc1(nes).state().shift, mmc1(nes).state().control);

    load(&mut nes, 0x8000, 0x1C);
    nes.bus.write_access(0x8000, 1);
    run_to_idle(&mut nes, 0xE000);
    assert_eq!(state(&nes), (0, 0, 0x1C), "INC on $FF resets and ignores the $00");
    run_to_idle(&mut nes, 0xE009);
    assert_eq!(state(&nes), (1, 0, 0x1C), "INC on $00 shifts in one 0 bit");
    // Reset again (and set the carry), then RRA: $01 >> 1 with carry in is $80.
    run_to_idle(&mut nes, 0xE000);
    run_to_idle(&mut nes, 0xE00F);
    assert_eq!(state(&nes), (0, 0, 0x1C), "RRA's second write resets");
    nes.cpu.a = 1;
    run_to_idle(&mut nes, 0xE015);
    assert_eq!(state(&nes), (2, 3, 0x1C), "STA, STA");
}

#[test]
fn save_state_round_trip() {
    let mut nes = skrom();
    load(&mut nes, 0x8000, 0x1A);
    load(&mut nes, 0xA000, 3);
    load(&mut nes, 0xC000, 12);
    load(&mut nes, 0xE000, 0x14);
    nes.bus.write_access(0x8000, 1);
    let state = nes.save_state();
    let snap = nes.bus.mapper.snapshot();
    let windows = (prg_windows(&nes), chr_windows(&nes));
    nes.bus.write_access(0x8000, 0x80);
    load(&mut nes, 0xE000, 1);
    load(&mut nes, 0xA000, 0);
    assert_ne!((prg_windows(&nes), chr_windows(&nes)), windows);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.snapshot(), snap);
    assert_eq!((prg_windows(&nes), chr_windows(&nes)), windows);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    assert_eq!(nes.bus.arena.access(0x6000), Access::None, "PRG-RAM disabled again");
    assert_eq!(nes.bus.read_access(0xC000), 4, "fastmem view rebuilt");
}

#[test]
fn power_on_resets_the_registers() {
    let mut nes = skrom();
    load(&mut nes, 0x8000, 0x13);
    load(&mut nes, 0xE000, 0x13);
    nes.bus.write_access(0x8000, 1);
    nes.power_on();
    let s = mmc1(&nes).state();
    assert_eq!((s.control, s.shift_count), (0x0C, 0));
    assert_eq!(prg_windows(&nes), [0, 7]);
    assert_eq!(nes.bus.arena.access(0x6000), Access::ReadWrite);
}

#[test]
fn game_genie_patch_follows_bank_switches() {
    let mut nes = skrom();
    nes.set_rom_patches(vec![RomPatch { addr: 0x8000, value: 0xEE, compare: Some(3) }]).unwrap();
    for (bank, expected) in [(3u8, 0xEE), (4, 4), (3, 0xEE)] {
        load(&mut nes, 0xE000, bank);
        assert_eq!(nes.bus.read_access(0x8000), expected, "bank {bank}");
    }
}

// ---------------------------------------------------------------------- lazy PPU

/// Everything the program can observe, plus the picture.
fn observable(nes: &Nes) -> (Vec<u8>, Vec<u8>, Vec<u16>, String, u64) {
    let c = &nes.cpu;
    let regs = vec![c.a, c.x, c.y, c.s, c.p, c.pc as u8, (c.pc >> 8) as u8];
    let mut ram = nes.bus.arena.region_dump(Region::Ram);
    ram.extend(nes.bus.arena.region_dump(Region::PrgRam));
    (regs, ram, nes.frame_buffer().to_vec(), format!("{:?}", nes.bus.mapper.snapshot()), nes.cycles())
}

/// The PPU runs lazily and is caught up before MMC1 writes that change what it shows; a PPU
/// caught up at every dot must give the same results.
fn compare_with_lockstep(cart: &Cartridge, frames: u64, what: &str) {
    let mut fast = Nes::new(cart).unwrap();
    let mut slow = Nes::new(cart).unwrap();
    slow.bus.set_ppu_lockstep(true);
    for frame in 0..frames {
        fast.run_frame();
        slow.run_frame();
        let (a, b) = (observable(&fast), observable(&slow));
        assert!(a.4 == b.4 && a.0 == b.0, "{what}: frame {frame}: CPU differs");
        assert!(a.1 == b.1, "{what}: frame {frame}: RAM differs");
        assert!(a.3 == b.3, "{what}: frame {frame}: mapper differs\n{}\n{}", a.3, b.3);
        assert!(a.2 == b.2, "{what}: frame {frame}: pixels differ");
    }
}

/// Serial load of A into the register at `addr` (A is shifted out).
fn serial(code: &mut Vec<u8>, addr: u16) {
    let [lo, hi] = addr.to_le_bytes();
    for i in 0..5 {
        code.extend_from_slice(&[0x8D, lo, hi]); // STA addr
        if i < 4 {
            code.push(0x4A); // LSR A
        }
    }
}

/// With rendering on, the main loop keeps switching CHR banks, CHR mode and mirroring, so the
/// picture depends on the exact timing of every fifth write.
#[test]
fn mid_frame_writes_match_a_lockstep_ppu() {
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x8D, 0x00, 0x20, 0x8D, 0x01, 0x20, // LDA #0 STA $2000 STA $2001
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0x2C, 0x02, 0x20, 0x10, 0xFB, // BIT $2002 BPL *-3
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
    ];
    for color in [0x0F, 0x16, 0x2A, 0x12] {
        code.extend_from_slice(&[0xA9, color, 0x8D, 0x07, 0x20]);
    }
    // Vertical mirroring, then different tiles in the two nametables (so that the one-screen
    // modes show different pictures).
    code.extend_from_slice(&[0xA9, 0x0E]);
    serial(&mut code, 0x8000);
    code.extend_from_slice(&[0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, 0xA2, 0x00]);
    code.extend_from_slice(&[0x8A, 0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xF9]); // TXA STA $2007 INX BNE
    code.extend_from_slice(&[0xA9, 0x24, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]);
    code.extend_from_slice(&[0x8A, 0x49, 0x5A, 0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xF7]); // ... EOR #$5A ...
    code.extend_from_slice(&[0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20]); // scroll 0, 0
    code.extend_from_slice(&[0xA9, 0x1E, 0x8D, 0x01, 0x20, 0xA2, 0x00]); // rendering on; LDX #0
    let main = 0xE000 + code.len() as u16;
    code.push(0x8A); // TXA
    serial(&mut code, 0xA000);
    code.extend_from_slice(&[0x8A, 0x29, 0x13, 0x09, 0x0C]); // TXA AND #$13 ORA #$0C
    serial(&mut code, 0x8000);
    code.extend_from_slice(&[0x8A, 0x49, 0xFF]); // TXA EOR #$FF
    serial(&mut code, 0xC000);
    code.extend_from_slice(&[0xE8, 0x4C, main as u8, (main >> 8) as u8]); // INX JMP main
    let mut img = image(8, 32, 0x2000, 0, &code);
    // Reset vector of the last bank -> $E000.
    let reset = img.len() - 32 * 0x1000 - 4;
    img[reset..reset + 2].copy_from_slice(&[0x00, 0xE0]);
    compare_with_lockstep(&Cartridge::from_bytes(&img).unwrap(), 10, "CHR switching program");
}

fn external_mmc1_roms() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::from(format!("{ROOT}/tests/roms/external"))];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("nes"))
                && Cartridge::load(&p).is_ok_and(|c| matches!(c.header.mapper, 1 | 155))
            {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn external_roms_match_a_lockstep_ppu() {
    let roms = external_mmc1_roms();
    if roms.is_empty() {
        eprintln!("skipping: run scripts/fetch-test-roms.sh to enable");
        return;
    }
    for p in &roms {
        let name = p.strip_prefix(Path::new(ROOT)).unwrap_or(p).display().to_string();
        compare_with_lockstep(&Cartridge::load(p).unwrap(), 90, &name);
    }
}
