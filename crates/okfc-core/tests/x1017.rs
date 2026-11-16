//! Mappers 82 and 552 (Taito X1-017): the register decoding, PRG banking in both bit orders,
//! CHR banking with its inversion, the mirroring, the chip's RAM with its three enables and
//! battery, the pull-downs, header checks, register writes while the PPU renders, in batches
//! like dot by dot, and save states, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::x1017::{RAM_KEYS, RAM_LEN, X1017, X1017State};
use okfc_core::mapper::{Mapper, MapperError, MapperSnapshot};

/// 8 KiB PRG-ROM banks of the test board (128 KiB, like the games).
const PRG_BANKS: usize = 16;
/// 1 KiB CHR-ROM banks of the test images: 256 KiB, as many as the registers reach.
const CHR_BANKS: usize = 256;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    /// 82, or 552 (always NES 2.0).
    mapper: u16,
    /// NES 2.0 (else iNES 1.0, whose battery flag stands for 8 KiB of PRG-NVRAM).
    nes2: bool,
    /// The chip's RAM is battery-backed.
    battery: bool,
    /// Vertical mirroring at power-on (else horizontal).
    vertical: bool,
    /// 8 KiB of CHR-RAM instead of CHR-ROM.
    chr_ram: bool,
}

/// Like SD Keiji Blader's NES 2.0 header: 8 KiB of PRG-NVRAM, horizontal mirroring.
const M82: Header = Header { mapper: 82, nes2: true, battery: true, vertical: false, chr_ram: false };
/// The same game as mapper 552.
const M552: Header = Header { mapper: 552, ..M82 };

/// Mapper 82 or 552 image: 8 KiB PRG banks as given, 1 KiB CHR banks with their number in the
/// first byte and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { CHR_BANKS / 8 };
    let [lo, hi] = h.mapper.to_le_bytes();
    let flags6 = (lo & 0x0F) << 4 | u8::from(h.battery) << 1 | u8::from(h.vertical);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom as u8, flags6];
    if h.nes2 {
        // 8 KiB (64 << 7) of PRG-NVRAM, or of PRG-RAM without the battery: the header cannot give
        // the chip's 5 KiB.
        let ram = if h.battery { 0x70 } else { 0x07 };
        img.extend_from_slice(&[lo & 0xF0 | 0x08, hi, 0, ram, if h.chr_ram { 0x07 } else { 0 }, 0, 0, 0, 0]);
    } else {
        assert_eq!(hi, 0, "an iNES 1.0 header has 8 mapper bits");
        img.extend_from_slice(&[lo & 0xF0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }
    img.extend_from_slice(prg);
    if !h.chr_ram {
        for bank in 0..CHR_BANKS {
            img.push(bank as u8);
            img.extend((1..0x400u32).map(|i| (i.wrapping_mul(29) ^ (i >> 4) ^ (bank as u32 * 13)) as u8));
        }
    }
    img
}

/// PRG with bank markers and vectors pointing at an endless loop at $E001.
fn idle_prg(banks: usize) -> Vec<u8> {
    let mut prg = vec![0xEA; banks * 0x2000];
    for b in 0..banks {
        prg[b * 0x2000] = b as u8;
    }
    let last = (banks - 1) * 0x2000;
    prg[last + 1..last + 4].copy_from_slice(&[0x4C, 0x01, 0xE0]); // $E001: JMP $E001
    prg[last + 0x1FFA..].copy_from_slice(&[0x01, 0xE0, 0x01, 0xE0, 0x01, 0xE0]);
    prg
}

/// The 8 KiB banks of a mapper 82 image of 128 KiB in the ROM's order, which mapper 552 gives:
/// bank `b` of the image is the ROM's bank with the four bits of `b` reversed.
fn rom_order(prg: &[u8]) -> Vec<u8> {
    assert_eq!(prg.len(), 0x20000);
    let mut rom = vec![0; prg.len()];
    for (b, bank) in prg.chunks(0x2000).enumerate() {
        let to = usize::from((b as u8).reverse_bits() >> 4);
        rom[to * 0x2000..][..0x2000].copy_from_slice(bank);
    }
    rom
}

fn cart(h: Header, prg: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(h, prg)).unwrap()
}

fn console(h: Header) -> Nes {
    Nes::new(&cart(h, &idle_prg(PRG_BANKS))).unwrap()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &X1017 {
    match &nes.bus.mapper {
        Mapper::X1017(m) => m,
        _ => panic!("not an X1-017 board"),
    }
}

/// Bank markers at $8000, $A000, $C000 and $E000.
fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
}

/// CHR bank visible in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|i| nes.bus.ppu.peek_vram(&nes.bus.mapper, i as u16 * 0x400))
}

/// Read `addr` with `open_bus` left on the data bus.
fn read_with_bus(nes: &mut Nes, addr: u16, open_bus: u8) -> u8 {
    nes.bus.open_bus = open_bus;
    nes.bus.read_access(addr)
}

/// Enable the three parts of the RAM.
fn enable_ram(nes: &mut Nes) {
    for (r, key) in RAM_KEYS.into_iter().enumerate() {
        write(nes, 0x7EF7 + r as u16, key);
    }
}

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks_at_power_on() {
    for (h, number, name) in [(M82, 82, "Taito X1-017 (mapper 82 bank order)"), (M552, 552, "Taito X1-017")] {
        let mut nes = console(h);
        assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (number, name));
        assert_eq!(prg_windows(&nes), [0, 0, 0, 15], "{h:?}");
        // So does the power button.
        for (addr, v) in [(0x7EFA, 0x24), (0x7EFB, 0x28), (0x7EFC, 0x2C), (0x7EF6, 3)] {
            write(&mut nes, addr, v);
        }
        nes.power_on();
        assert_eq!(prg_windows(&nes), [0, 0, 0, 15], "{h:?}");
        let s = board(&nes).state();
        assert!(!s.vertical && !s.chr_inverted, "{h:?}: the header's horizontal mirroring");
    }
}

#[test]
fn mapper_552_takes_prg_a13_to_a18_from_bits_5_to_0() {
    let mut nes = Nes::new(&cart(M552, &idle_prg(64))).unwrap();
    // Each bit alone, and bits 6 and 7, which the chip does not keep.
    for (v, bank) in [(0x20, 1), (0x10, 2), (0x08, 4), (0x04, 8), (0x02, 16), (0x01, 32), (0xC0, 0), (0x3F, 63)] {
        write(&mut nes, 0x7EFA, v);
        assert_eq!(prg_windows(&nes)[0], bank, "{v:02X}");
    }
    write(&mut nes, 0x7EFB, 0x96);
    write(&mut nes, 0x7EFC, 0x0B);
    assert_eq!(prg_windows(&nes), [63, 0b011010, 0b110100, 63]);
    assert_eq!(board(&nes).state().prg_banks, [0x3F, 0x16, 0x0B]);
    // 128 KiB: A17 and A18 (bits 1 and 0) reach nothing, as on the games' boards.
    let mut nes = console(M552);
    write(&mut nes, 0x7EFA, 0x27);
    assert_eq!(prg_windows(&nes)[0], 9);
}

#[test]
fn mapper_82_takes_the_image_bank_from_bits_2_to_5() {
    let mut nes = console(M82);
    for (v, bank) in [(0x04, 1), (0x08, 2), (0x10, 4), (0x20, 8), (0x3C, 15), (0xC3, 0), (0x2B, 10)] {
        write(&mut nes, 0x7EFA, v);
        assert_eq!(prg_windows(&nes)[0], bank, "{v:02X}");
    }
    write(&mut nes, 0x7EFB, 0x0C);
    write(&mut nes, 0x7EFC, 0x34);
    assert_eq!(prg_windows(&nes), [10, 3, 13, 15]);
    // Smaller images wrap the bank numbers at their size.
    let mut small = Nes::new(&cart(M82, &idle_prg(4))).unwrap();
    write(&mut small, 0x7EFA, 0x1C);
    assert_eq!(prg_windows(&small), [3, 0, 0, 3]);
}

#[test]
fn both_numbers_show_the_same_rom() {
    // The ROM in mapper 82's order and in its own: every register value shows the same bank.
    let prg = idle_prg(PRG_BANKS);
    let mut m82 = Nes::new(&cart(M82, &prg)).unwrap();
    let mut m552 = Nes::new(&cart(M552, &rom_order(&prg))).unwrap();
    for v in 0..=255u8 {
        for nes in [&mut m82, &mut m552] {
            write(nes, 0x7EFA, v);
            write(nes, 0x7EFB, v ^ 0x15);
            write(nes, 0x7EFC, v ^ 0x2A);
        }
        assert_eq!(prg_windows(&m82), prg_windows(&m552), "{v:02X}");
    }
}

#[test]
fn registers_answer_at_7ef0_7eff_only() {
    for h in [M82, M552] {
        let mut nes = console(h);
        // The chip sees A0-A14 and /ROMSEL: no mirrors.
        for addr in [0x7E7A, 0x7EEA, 0x7FFA, 0x7CFA, 0x6EFA, 0x5EFA, 0xFEFA, 0x7F7A] {
            write(&mut nes, addr, 0x3C);
        }
        assert_eq!(prg_windows(&nes), [0, 0, 0, 15], "{h:?}");
        for addr in [0x7E70, 0x7E76, 0x7FF0, 0x7FF6, 0xFEF0, 0xFEF6] {
            write(&mut nes, addr, 0x33);
        }
        assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "{h:?}");
        assert!(!board(&nes).state().vertical, "{h:?}");
    }
}

#[test]
fn chr_banks_and_their_inversion() {
    let mut nes = console(M82);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on");
    // The 2 KiB banks ignore bit 0; the 1 KiB ones take all eight bits.
    let registers = [0x41, 0xFE, 0x80, 0x7F, 0xA5, 0x5A];
    for (r, &v) in registers.iter().enumerate() {
        write(&mut nes, 0x7EF0 + r as u16, v);
    }
    let normal = [0x40, 0x41, 0xFE, 0xFF, 0x80, 0x7F, 0xA5, 0x5A];
    assert_eq!(chr_windows(&nes), normal);
    assert_eq!(board(&nes).state().chr_banks, registers);
    // $7EF6 bit 1 swaps the halves: the 2 KiB banks at $1000-$1FFF.
    write(&mut nes, 0x7EF6, 0x02);
    assert_eq!(chr_windows(&nes), [0x80, 0x7F, 0xA5, 0x5A, 0x40, 0x41, 0xFE, 0xFF]);
    assert!(board(&nes).state().chr_inverted);
    // Bit 0 is the mirroring and the rest nothing.
    write(&mut nes, 0x7EF6, 0xFD);
    assert_eq!(chr_windows(&nes), normal);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    write(&mut nes, 0x7EF6, 0x03);
    write(&mut nes, 0x7EF2, 0x11);
    write(&mut nes, 0x7EF1, 0x23);
    assert_eq!(chr_windows(&nes), [0x11, 0x7F, 0xA5, 0x5A, 0x40, 0x41, 0x22, 0x23]);
    assert_eq!(prg_windows(&nes), [0, 0, 0, 15]);
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = console(Header { chr_ram: true, ..M552 });
    for (r, v) in [(0, 6), (1, 4), (2, 3), (3, 2), (4, 1), (5, 0xF8)] {
        write(&mut nes, 0x7EF0 + r, v);
    }
    for w in 0..8u16 {
        nes.bus.mapper.ppu_write(w * 0x400 + 1, 0xA0 + w as u8);
    }
    // 8 KiB: the bank numbers wrap at 8, so window 7 shows bank 0.
    let page = |nes: &Nes, n: usize| nes.bus.mapper.chr_peek(n * 0x400 + 1);
    assert_eq!([6, 7, 4, 5, 3, 2, 1, 0].map(|n| page(&nes, n)), [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7]);
    // Inverted, window 0 shows bank 3.
    write(&mut nes, 0x7EF6, 0x02);
    nes.bus.mapper.ppu_write(1, 0x5C);
    assert_eq!(page(&nes, 3), 0x5C);
}

#[test]
fn mirroring() {
    let mut nes = console(M552);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "the header's at power-on");
    let vertical = console(Header { vertical: true, ..M552 });
    assert_eq!(vertical.bus.mapper.mirroring(), Mirroring::Vertical, "the header's at power-on");
    for (v, m) in [(0x01, Mirroring::Vertical), (0x02, Mirroring::Horizontal), (0xFF, Mirroring::Vertical)] {
        write(&mut nes, 0x7EF6, v);
        assert_eq!(nes.bus.mapper.mirroring(), m, "{v:02X}");
    }
    // Writes to $2000 land in CIRAM where the mirroring says.
    write(&mut nes, 0x7EF6, 0x00);
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2405), 0x77, "horizontal");
    write(&mut nes, 0x7EF6, 0x01);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2805), 0x77, "vertical");
    let m = &nes.bus.mapper;
    assert!((0x7EF0..=0x7EF6).all(|a| m.write_reaches_ppu(a, 0)));
    assert!((0x7EF7..=0x7EFF).all(|a| !m.write_reaches_ppu(a, 0)));
    assert!(![0x7E70, 0x7E76, 0x6000, 0x8000, 0xFEF0].iter().any(|&a| m.write_reaches_ppu(a, 0)));
}

#[test]
fn unsupported_headers_are_rejected() {
    let make = |prg: &[u8], h: Header| Nes::new(&cart(h, prg));
    // Mapper 552: a power of two from 16 to 512 KiB of PRG-ROM.
    assert!(make(&idle_prg(64), M552).is_ok());
    assert!(make(&idle_prg(2), M552).is_ok());
    assert!(make(&idle_prg(128), M552).is_err());
    assert!(make(&idle_prg(6), M552).is_err());
    // Mapper 82: at most 128 KiB, which its four bank bits reach.
    assert!(make(&idle_prg(16), M82).is_ok());
    let err = make(&idle_prg(32), M82).unwrap_err();
    assert!(err.to_string().contains("mapper 82 PRG-ROM"), "{err}");
    // At most 256 KiB of CHR (the test images have that much).
    let mut img = image(M552, &idle_prg(16));
    img[5] = 64;
    img.extend(std::iter::repeat_n(0, 0x40000));
    let err = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("X1-017 CHR"), "{err}");
}

// ---------------------------------------------------------------------- RAM

#[test]
fn each_part_of_the_ram_has_its_key() {
    let parts = [0x6000u16, 0x6800, 0x7000];
    let mut nes = console(M552);
    // Disabled at power-on: reads give 0 whatever the bus held, and writes are lost.
    for &at in &parts {
        write(&mut nes, at, 0x12);
        assert_eq!(read_with_bus(&mut nes, at, 0x7F), 0x00, "${at:04X}");
    }
    assert!(board(&nes).state().ram.iter().all(|&b| b == 0));
    for (part, (&at, key)) in parts.iter().zip(RAM_KEYS).enumerate() {
        // Another part's key enables nothing.
        write(&mut nes, 0x7EF7 + part as u16, RAM_KEYS[(part + 1) % 3]);
        write(&mut nes, at + 5, 0x40 + part as u8);
        assert_eq!(read_with_bus(&mut nes, at + 5, 0x7F), 0, "${at:04X} with another key");
        write(&mut nes, 0x7EF7 + part as u16, key);
        let s = board(&nes).state();
        assert_eq!(s.ram_enabled, std::array::from_fn(|p| p == part), "part {part}");
        write(&mut nes, at + 5, 0x50 + part as u8);
        assert_eq!(nes.bus.read_access(at + 5), 0x50 + part as u8, "${at:04X}");
        // The others stay off.
        for (other, &o) in parts.iter().enumerate().filter(|&(p, _)| p != part) {
            write(&mut nes, o + 6, 0x99);
            assert_eq!(read_with_bus(&mut nes, o + 6, 0x7F), 0, "${o:04X} while part {part} is on");
            assert_eq!(board(&nes).state().ram[usize::from(o - 0x6000) + 6], 0, "part {other}");
        }
        // Any other value disables it again.
        write(&mut nes, 0x7EF7 + part as u16, key ^ 0x80);
        assert_eq!(read_with_bus(&mut nes, at + 5, 0x7F), 0, "${at:04X} disabled again");
    }
    // Each part ends where the next begins, and the third at $73FF.
    enable_ram(&mut nes);
    for (addr, v) in [(0x67FF, 1), (0x6800, 2), (0x6FFF, 3), (0x7000, 4), (0x73FF, 5)] {
        write(&mut nes, addr, v);
    }
    let ram = &board(&nes).state().ram;
    assert_eq!([ram[0x7FF], ram[0x800], ram[0xFFF], ram[0x1000], ram[0x13FF]], [1, 2, 3, 4, 5]);
    assert_eq!([ram[5], ram[0x805], ram[0x1005]], [0x50, 0x51, 0x52]);
    // Nothing answers at $7400-$7FFF: it reads 0, and writes there reach no RAM and no register.
    for addr in [0x7400, 0x7800, 0x7C00, 0x7EEF, 0x7F00] {
        write(&mut nes, addr, 0xEE);
        assert_eq!(read_with_bus(&mut nes, addr, 0x6A), 0, "${addr:04X}");
    }
    assert!(!board(&nes).state().ram.contains(&0xEE));
    assert_eq!(prg_windows(&nes), [0, 0, 0, 15]);
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0, "no PRG-RAM besides the chip's");
}

#[test]
fn the_pull_downs_read_as_0() {
    let mut nes = console(M82);
    write(&mut nes, 0x7EF6, 0x03);
    write(&mut nes, 0x7EFA, 0x3C);
    // The write-only registers, the rest of $4020-$7FFF, and the disabled RAM.
    for addr in [0x7EF0, 0x7EF6, 0x7EFA, 0x7EFF, 0x4020, 0x5000, 0x5FFF, 0x6000, 0x7400, 0x7FFF] {
        assert_eq!(read_with_bus(&mut nes, addr, 0xA5), 0, "${addr:04X}");
    }
    assert_eq!(nes.bus.peek(0x6000), 0, "the debugger's view");
}

#[test]
fn battery_keeps_the_ram() {
    // NES 2.0 headers give 8 KiB of PRG-NVRAM, as an iNES 1.0 header's battery flag does, which
    // are the chip's 5 KiB.
    for h in [M82, M552, Header { nes2: false, ..M82 }] {
        let mut nes = console(h);
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0, "{h:?}");
        enable_ram(&mut nes);
        write(&mut nes, 0x6000, 0x55);
        write(&mut nes, 0x6ABC, 0x66);
        write(&mut nes, 0x73FF, 0xAA);
        let saved = nes.battery_ram();
        assert_eq!(saved.len(), RAM_LEN, "{h:?}");
        assert_eq!((saved[0], saved[0xABC], saved[RAM_LEN - 1]), (0x55, 0x66, 0xAA), "{h:?}");
        // The power button keeps it, and disables it.
        nes.power_on();
        assert_eq!(read_with_bus(&mut nes, 0x73FF, 0x01), 0x00, "{h:?}");
        enable_ram(&mut nes);
        assert_eq!(nes.bus.read_access(0x73FF), 0xAA, "{h:?}");
        // A save file restores it.
        let mut fresh = console(h);
        let mut data = saved.clone();
        data[1] = 0x42;
        fresh.load_battery_ram(&data);
        enable_ram(&mut fresh);
        assert_eq!([fresh.bus.read_access(0x6000), fresh.bus.read_access(0x6001)], [0x55, 0x42], "{h:?}");
    }
    // Without the battery, there is nothing to save, and the power button clears the RAM.
    let mut nes = console(Header { battery: false, ..M552 });
    enable_ram(&mut nes);
    write(&mut nes, 0x7010, 0x5A);
    assert!(nes.battery_ram().is_empty());
    nes.power_on();
    enable_ram(&mut nes);
    assert_eq!(nes.bus.read_access(0x7010), 0);
}

// ---------------------------------------------------------------------- save states

#[test]
fn save_state_restores_the_registers_and_the_ram() {
    let mut nes = console(M552);
    enable_ram(&mut nes);
    for (addr, value) in
        [(0x7EFA, 0x20), (0x7EFB, 0x10), (0x7EFC, 0x30), (0x7EF6, 3), (0x7EF3, 0x33), (0x7EF8, 0), (0x6005, 0x99)]
    {
        write(&mut nes, addr, value);
    }
    let state = nes.save_state();
    for (addr, value) in [(0x6005, 0), (0x7EFA, 1), (0x7EFB, 2), (0x7EFC, 3), (0x7EF6, 0), (0x7EF3, 0), (0x7EF8, 0x69)]
    {
        write(&mut nes, addr, value);
    }
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [1, 2, 3, 15]);
    assert_eq!(chr_windows(&nes), [4, 0x33, 6, 7, 0, 1, 2, 3]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    assert_eq!(board(&nes).state().ram_enabled, [true, false, true]);
    assert_eq!(nes.bus.read_access(0x6005), 0x99, "the RAM, enabled");
}

#[test]
fn restore_refuses_states_the_board_cannot_reach() {
    let state = |prg_banks, ram_len| MapperSnapshot::X1017 {
        state: X1017State {
            prg_banks,
            chr_banks: [0; 6],
            vertical: true,
            chr_inverted: true,
            ram_enabled: [true, false, true],
            ram: vec![0; ram_len],
        },
        chr_ram: None,
    };
    for h in [M82, M552] {
        let mut nes = console(h);
        assert!(nes.bus.mapper.restore(&state([3, 4, 0x3F], RAM_LEN)).is_ok(), "{h:?}");
        for bad in [state([0x40, 4, 5], RAM_LEN), state([3, 4, 5], 0x2000)] {
            assert!(matches!(nes.bus.mapper.restore(&bad), Err(MapperError::StateMismatch)), "{h:?}: {bad:?}");
        }
    }
}

// ---------------------------------------------------------------------- rendering

fn poke(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
}

/// A program that keeps rewriting the CHR banks, their inversion, the mirroring, the PRG banks,
/// the RAM enables, the pattern tables and the sprite size through $2000, with background and
/// sprites on, so that the writes land anywhere in the lines. It scrolls too, so that the
/// mirroring shows.
fn busy_program() -> Vec<u8> {
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x1E, 0x8D, 0x01, 0x20, // LDA #$1E STA $2001
        0xA2, 0x00, // LDX #$00
    ];
    let main = 0xE010 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0xE8, 0x8A, // INX TXA
        0x8D, 0xF0, 0x7E, 0x49, 0x85, // STA $7EF0 EOR #$85
        0x8D, 0xF5, 0x7E, 0x49, 0x0B, // STA $7EF5 EOR #$0B
        0x8D, 0xF3, 0x7E, 0x49, 0x96, // STA $7EF3 EOR #$96
        0x8D, 0xF1, 0x7E, 0x4A, // STA $7EF1 LSR A
        0x8D, 0xF6, 0x7E, 0x8A, // STA $7EF6 TXA        ; mirroring and inversion
        0x8D, 0xFA, 0x7E, 0x0A, // STA $7EFA ASL A
        0x8D, 0xF7, 0x7E, 0x8D, 0x00, 0x60, // STA $7EF7 STA $6000 ; a RAM enable
        0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // STA $2005 STA $2005
        0x29, 0x3B, 0x8D, 0x00, 0x20, // AND #$3B STA $2000
        0xA0, 0x1D, 0x88, 0xD0, 0xFD, // LDY #$1D: DEY BNE
    ]);
    let [lo, hi] = main.to_le_bytes();
    code.extend([0x4C, lo, hi]);
    code
}

#[test]
fn register_writes_render_like_dot_by_dot() {
    let mut prg = idle_prg(16);
    let code = busy_program();
    let last = prg.len() - 0x2000;
    prg[last + 0x10..][..code.len()].copy_from_slice(&code);
    prg[last + 0x0F] = 0x40; // RTI
    prg[last + 0x1FFA..].copy_from_slice(&[0x0F, 0xE0, 0x10, 0xE0, 0x0F, 0xE0]);
    for h in [M82, M552] {
        let cart = cart(h, &prg);
        let make = || {
            let mut nes = Nes::new(&cart).unwrap();
            for i in 0..0x1000u16 {
                poke(&mut nes, 0x2000 + i, (i * 7 + i / 32 * 3) as u8);
            }
            for i in 0..32u16 {
                poke(&mut nes, 0x3F00 + i, (i * 5) as u8 & 0x3F);
            }
            for n in 0..64u8 {
                let sprite = [n.wrapping_mul(4), n.wrapping_mul(13), n & 0xC3, n.wrapping_mul(37)];
                for (k, v) in sprite.into_iter().enumerate() {
                    nes.bus.ppu.poke_oam(n * 4 + k as u8, v);
                }
            }
            nes
        };
        let (mut fast, mut dots, mut lockstep) = (make(), make(), make());
        dots.bus.ppu.fast_path = false;
        // Caught up at every dot: a write that switched banks or the mirroring without catching
        // the PPU up first would show here.
        lockstep.bus.set_ppu_lockstep(true);
        for frame in 0..8 {
            fast.run_frame();
            dots.run_frame();
            lockstep.run_frame();
            assert!(fast.frame_buffer() == dots.frame_buffer(), "{h:?} frame {frame}: pixels (dots)");
            assert!(fast.frame_buffer() == lockstep.frame_buffer(), "{h:?} frame {frame}: pixels (lockstep)");
            assert!(fast.save_state() == dots.save_state(), "{h:?} frame {frame}: state differs");
        }
        let s = board(&fast).state();
        assert!(s.chr_banks != [0, 2, 4, 5, 6, 7], "{h:?}: the loop ran");
        assert!(s.ram[0] != 0, "{h:?}: the loop wrote the RAM while $CA enabled it");
    }
}
