//! Mappers 80 and 207 (Taito X1-005): the register decoding and its mirror at $7E70, PRG and
//! CHR banking, the mirroring, mapper 207's nametables from the CHR banks, the chip's RAM with
//! its enable, mirror and battery, header checks, register writes while the PPU renders, in
//! batches like dot by dot, and save states, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::x1005::{RAM_LEN, X1005, X1005State};
use okfc_core::mapper::{Mapper, MapperError, MapperSnapshot, Nametable};

/// 8 KiB PRG-ROM banks of the test board (256 KiB, like Fudou Myouou Den).
const PRG_BANKS: usize = 32;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    /// 80, or 207 for Fudou Myouou Den's board.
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

/// Like Minelvaton Saga's NES 2.0 header: 128 bytes of PRG-NVRAM, horizontal mirroring.
const M80: Header = Header { mapper: 80, nes2: true, battery: true, vertical: false, chr_ram: false };
/// Like Fudou Myouou Den's: 128 bytes of volatile PRG-RAM.
const M207: Header = Header { mapper: 207, battery: false, ..M80 };

impl Header {
    /// 1 KiB CHR-ROM banks: 256 KiB, as many as the registers reach, or 128 KiB on mapper 207,
    /// whose CHR A17 drives CIRAM A10.
    fn chr_banks(self) -> usize {
        if self.mapper == 207 { 128 } else { 256 }
    }
}

/// Mapper 80 or 207 image: 8 KiB PRG banks starting with their bank number, 1 KiB CHR banks
/// with their number in the first byte and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { h.chr_banks() / 8 };
    let mapper = h.mapper as u8;
    let flags6 = (mapper & 0x0F) << 4 | u8::from(h.battery) << 1 | u8::from(h.vertical);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom as u8, flags6];
    if h.nes2 {
        // 128 bytes (64 << 1) of PRG-RAM or PRG-NVRAM.
        let ram = if h.battery { 0x10 } else { 0x01 };
        img.extend_from_slice(&[mapper & 0xF0 | 0x08, 0, 0, ram, if h.chr_ram { 0x07 } else { 0 }, 0, 0, 0, 0]);
    } else {
        img.extend_from_slice(&[mapper & 0xF0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }
    img.extend_from_slice(prg);
    if !h.chr_ram {
        for bank in 0..h.chr_banks() {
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

fn cart(h: Header, prg: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(h, prg)).unwrap()
}

fn console(h: Header) -> Nes {
    Nes::new(&cart(h, &idle_prg(PRG_BANKS))).unwrap()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &X1005 {
    match &nes.bus.mapper {
        Mapper::X1005(m) => m,
        _ => panic!("not an X1-005 board"),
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

/// The CIRAM page that each nametable, at PPU A10-A12 0-7 ($2000-$3C00), shows.
fn nametables(nes: &Nes) -> [Nametable; 8] {
    std::array::from_fn(|t| nes.bus.mapper.nametable(t as u16))
}

/// Read `addr` with `open_bus` left on the data bus.
fn read_with_bus(nes: &mut Nes, addr: u16, open_bus: u8) -> u8 {
    nes.bus.open_bus = open_bus;
    nes.bus.read_access(addr)
}

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks_at_power_on() {
    for (h, number, name) in [(M80, 80, "Taito X1-005"), (M207, 207, "Taito X1-005 (CIRAM A10 from CHR A17)")] {
        let mut nes = console(h);
        assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (number, name));
        assert_eq!(prg_windows(&nes), [0, 1, 2, 31]);
        // So does the power button.
        write(&mut nes, 0x7EFA, 9);
        write(&mut nes, 0x7EFC, 10);
        write(&mut nes, 0x7EFE, 11);
        write(&mut nes, 0x7EF6, 1);
        nes.power_on();
        assert_eq!(prg_windows(&nes), [0, 1, 2, 31]);
        assert!(!board(&nes).state().vertical, "the header's horizontal mirroring");
    }
    let small = cart(M80, &idle_prg(16));
    assert_eq!(prg_windows(&Nes::new(&small).unwrap()), [0, 1, 2, 15], "128 KiB, like Minelvaton Saga");
}

#[test]
fn prg_registers_and_their_mirrors() {
    let mut nes = console(M80);
    write(&mut nes, 0x7EFA, 0x05);
    write(&mut nes, 0x7EFC, 0x1A);
    write(&mut nes, 0x7EFE, 0x13);
    assert_eq!(prg_windows(&nes), [0x05, 0x1A, 0x13, 31]);
    // Each register answers at the odd address too, which Kyonshiizu 2 writes as well, and
    // only bits 0-5 count.
    write(&mut nes, 0x7EFB, 0xC7);
    write(&mut nes, 0x7EFD, 0x08);
    write(&mut nes, 0x7EFF, 0x3E);
    assert_eq!(prg_windows(&nes), [0x07, 0x08, 0x1E, 31]);
    assert_eq!(board(&nes).state().prg_banks, [0x07, 0x08, 0x3E]);
    // The chip does not see A7: the registers repeat at $7E70-$7E7F.
    write(&mut nes, 0x7E7A, 0x01);
    write(&mut nes, 0x7E7D, 0x02);
    write(&mut nes, 0x7E7E, 0x03);
    assert_eq!(prg_windows(&nes), [0x01, 0x02, 0x03, 31]);
    // But A4-A6 and A8-A15 (through /ROMSEL) count.
    for addr in [0x7EEA, 0x7E0A, 0x7FFA, 0x7CFA, 0x6EFA, 0x5EFA, 0xFEFA, 0xFE7A] {
        write(&mut nes, addr, 0x11);
    }
    assert_eq!(prg_windows(&nes), [0x01, 0x02, 0x03, 31]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
    // Smaller images wrap the bank numbers at their size.
    let mut small = Nes::new(&cart(M80, &idle_prg(16))).unwrap();
    write(&mut small, 0x7EFA, 0x13);
    write(&mut small, 0x7EFC, 0x3F);
    assert_eq!(prg_windows(&small), [3, 15, 2, 15]);
}

#[test]
fn chr_banks() {
    let mut nes = console(M80);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on");
    // The 2 KiB banks ignore bit 0; the 1 KiB ones take all eight bits.
    let registers = [0x41, 0xFE, 0x80, 0x7F, 0xA5, 0x5A];
    for (r, &v) in registers.iter().enumerate() {
        write(&mut nes, 0x7EF0 + r as u16, v);
    }
    assert_eq!(chr_windows(&nes), [0x40, 0x41, 0xFE, 0xFF, 0x80, 0x7F, 0xA5, 0x5A]);
    assert_eq!(board(&nes).state().chr_banks, registers);
    // At $7E70-$7E75 too.
    write(&mut nes, 0x7E70, 0x22);
    write(&mut nes, 0x7E75, 0x33);
    assert_eq!(chr_windows(&nes), [0x22, 0x23, 0xFE, 0xFF, 0x80, 0x7F, 0xA5, 0x33]);
    assert_eq!(prg_windows(&nes), [0, 1, 2, 31]);
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = console(Header { chr_ram: true, ..M80 });
    for (r, v) in [(0, 6), (1, 4), (2, 3), (3, 2), (4, 1), (5, 0xF8)] {
        write(&mut nes, 0x7EF0 + r, v);
    }
    for w in 0..8u16 {
        nes.bus.mapper.ppu_write(w * 0x400 + 1, 0xA0 + w as u8);
    }
    // 8 KiB: the bank numbers wrap at 8, so window 7 shows bank 0.
    let page = |n: usize| nes.bus.mapper.chr_peek(n * 0x400 + 1);
    assert_eq!([page(6), page(7), page(4), page(5)], [0xA0, 0xA1, 0xA2, 0xA3]);
    assert_eq!([page(3), page(2), page(1), page(0)], [0xA4, 0xA5, 0xA6, 0xA7]);
}

#[test]
fn mirroring() {
    let mut nes = console(M80);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "the header's at power-on");
    let vertical = console(Header { vertical: true, ..M80 });
    assert_eq!(vertical.bus.mapper.mirroring(), Mirroring::Vertical, "the header's at power-on");
    // Bit 0: 0 horizontal, 1 vertical; the others do nothing to it.
    for (v, m) in [(0x01, Mirroring::Vertical), (0x00, Mirroring::Horizontal), (0xFF, Mirroring::Vertical)] {
        write(&mut nes, 0x7EF6, v);
        assert_eq!(nes.bus.mapper.mirroring(), m, "{v:02X}");
    }
    write(&mut nes, 0x7E76, 0x00);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "$7E76");
    // $7EF7 is not a mirror of $7EF6.
    write(&mut nes, 0x7EF7, 0x01);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "$7EF7");
    // Writes to $2000 land in CIRAM where the mirroring says.
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2405), 0x77, "horizontal");
    write(&mut nes, 0x7EF6, 0x01);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2805), 0x77, "vertical");
    let m = &nes.bus.mapper;
    assert!((0x7EF0..=0x7EF6).all(|a| m.write_reaches_ppu(a, 0) && m.write_reaches_ppu(a & 0xFF7F, 0)));
    assert!((0x7EF7..=0x7EFF).all(|a| !m.write_reaches_ppu(a, 0)));
    assert!(![0x7F00, 0x7FF0, 0x8000, 0xFEF0, 0x6EF0].iter().any(|&a| m.write_reaches_ppu(a, 0)));
}

#[test]
fn mapper_207_takes_the_nametables_from_the_chr_banks() {
    let mut nes = console(Header { vertical: true, ..M207 });
    // The header's mirroring does not matter: bit 7 of the CHR banks is CIRAM A10.
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenLow);
    assert_eq!(nametables(&nes), [Nametable::Ciram(0); 8]);
    let p = Nametable::Ciram;
    // $7EF0 holds the page of $2000 and $2400, $7EF1 that of $2800 and $2C00, as for a pattern
    // address with the same A10-A12; $3000-$3EFF takes its pages from $7EF2-$7EF5.
    write(&mut nes, 0x7EF0, 0x80);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::FourScreen, "pages 1, 1, 0, 0");
    assert_eq!(&nametables(&nes)[..4], [p(1), p(1), p(0), p(0)]);
    write(&mut nes, 0x7EF1, 0x86);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh);
    write(&mut nes, 0x7EF0, 0x04);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    for (r, v) in [(2, 0x80), (3, 0x01), (4, 0xFF), (5, 0x7F)] {
        write(&mut nes, 0x7EF0 + r, v);
    }
    assert_eq!(nametables(&nes), [p(0), p(0), p(1), p(1), p(1), p(0), p(1), p(0)]);
    // Bit 7 does not reach the CHR-ROM, which ends at 128 KiB.
    assert_eq!(chr_windows(&nes), [0x04, 0x05, 0x06, 0x07, 0x00, 0x01, 0x7F, 0x7F]);
    // $7EF6 does nothing.
    for v in [0x00, 0x01] {
        write(&mut nes, 0x7EF6, v);
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "{v:02X}");
    }
    assert!(!board(&nes).state().vertical);
    assert!(!nes.bus.mapper.write_reaches_ppu(0x7EF6, 1));
    // Writes to $2000-$2FFF land in the pages the banks select, and $3000-$3EFF in theirs.
    let poke = |nes: &mut Nes, addr, v| nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, v);
    poke(&mut nes, 0x2010, 0x11);
    poke(&mut nes, 0x2810, 0x22);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2410), 0x11, "$2400 shares page 0");
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2C10), 0x22, "$2C00 shares page 1");
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x3410), 0x11, "$3400: $7EF3 selects page 0");
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x3810), 0x22, "$3800: $7EF4 selects page 1");
}

#[test]
fn unsupported_headers_are_rejected() {
    let make = |prg: &[u8], h: Header| Nes::new(&cart(h, prg));
    // A power of two from 16 to 512 KiB of PRG-ROM.
    assert!(make(&idle_prg(64), M80).is_ok());
    assert!(make(&idle_prg(128), M80).is_err());
    assert!(make(&idle_prg(6), M80).is_err());
    assert!(make(&idle_prg(2), M80).is_ok());
    // At most 256 KiB of CHR (the test images have that much), or 128 KiB on mapper 207.
    let mut img = image(M207, &idle_prg(16));
    img[5] = 32;
    img.extend(std::iter::repeat_n(0, 0x20000));
    let err = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("mapper 207 CHR"), "{err}");
    img[6] &= 0x0F;
    img[7] = 0x58; // mapper 80
    assert!(Nes::new(&Cartridge::from_bytes(&img).unwrap()).is_ok());
}

// ---------------------------------------------------------------------- RAM

#[test]
fn ram_answers_only_while_enabled() {
    let mut nes = console(M80);
    // Disabled at power-on: reads are open bus and writes are lost.
    write(&mut nes, 0x7F00, 0x12);
    assert_eq!(read_with_bus(&mut nes, 0x7F00, 0x7F), 0x7F);
    // $A3 to $7EF8 (or $7EF9) enables it.
    write(&mut nes, 0x7EF8, 0xA3);
    assert!(board(&nes).state().ram_enabled);
    assert_eq!(read_with_bus(&mut nes, 0x7F00, 0x7F), 0x00, "the write while disabled was lost");
    write(&mut nes, 0x7F00, 0x55);
    write(&mut nes, 0x7F7F, 0xAA);
    // 128 bytes, mirrored once: Kyonshiizu 2 signs its save at $7F80 and $7FFF.
    assert_eq!([nes.bus.read_access(0x7F80), nes.bus.read_access(0x7FFF)], [0x55, 0xAA]);
    write(&mut nes, 0x7FC0, 0x3C);
    assert_eq!(nes.bus.read_access(0x7F40), 0x3C);
    assert_eq!(board(&nes).state().ram[0x40], 0x3C);
    // Any other value disables it again, at $7EF9 or $7E78 as at $7EF8.
    for (addr, key, enabled) in [(0x7EF9, 0xA2, false), (0x7EF9, 0xA3, true), (0x7E78, 0x00, false)] {
        write(&mut nes, addr, key);
        assert_eq!(board(&nes).state().ram_enabled, enabled, "{key:02X} to ${addr:04X}");
        let expected = if enabled { 0x55 } else { 0x61 };
        assert_eq!(read_with_bus(&mut nes, 0x7F00, 0x61), expected, "{key:02X} to ${addr:04X}");
    }
    write(&mut nes, 0x7F00, 0x99);
    assert_eq!(board(&nes).state().ram[0], 0x55, "a write to the disabled RAM");
    // The registers and the rest of $6000-$7FFF read as open bus; there is no PRG-RAM.
    write(&mut nes, 0x7EF8, 0xA3);
    for addr in [0x6000, 0x7000, 0x7EF0, 0x7EF8, 0x7EFF, 0x7E70] {
        assert_eq!(read_with_bus(&mut nes, addr, 0x6A), 0x6A, "${addr:04X}");
    }
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
    write(&mut nes, 0x6000, 0x01);
    assert_eq!(prg_windows(&nes), [0, 1, 2, 31], "the write reached no register");
}

#[test]
fn battery_keeps_the_ram() {
    // NES 2.0 headers give 128 bytes of PRG-NVRAM; an iNES 1.0 header's battery flag stands
    // for 8 KiB, which is the same RAM.
    for h in [M80, Header { nes2: false, ..M80 }] {
        let mut nes = console(h);
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0, "{h:?}");
        write(&mut nes, 0x7EF8, 0xA3);
        write(&mut nes, 0x7F80, 0x55);
        write(&mut nes, 0x7FFF, 0xAA);
        let saved = nes.battery_ram();
        assert_eq!(saved.len(), RAM_LEN, "{h:?}");
        assert_eq!((saved[0], saved[RAM_LEN - 1]), (0x55, 0xAA), "{h:?}");
        // The power button keeps it, and disables it.
        nes.power_on();
        assert_eq!(read_with_bus(&mut nes, 0x7F00, 0x01), 0x01, "{h:?}");
        write(&mut nes, 0x7EF8, 0xA3);
        assert_eq!(nes.bus.read_access(0x7F7F), 0xAA, "{h:?}");
        // A save file restores it.
        let mut fresh = console(h);
        let mut data = saved.clone();
        data[1] = 0x42;
        fresh.load_battery_ram(&data);
        write(&mut fresh, 0x7EF8, 0xA3);
        assert_eq!([fresh.bus.read_access(0x7F00), fresh.bus.read_access(0x7F01)], [0x55, 0x42], "{h:?}");
    }
    // Without the battery, there is nothing to save, and the power button clears the RAM.
    let mut nes = console(M207);
    write(&mut nes, 0x7EF8, 0xA3);
    write(&mut nes, 0x7F10, 0x5A);
    assert!(nes.battery_ram().is_empty());
    nes.power_on();
    write(&mut nes, 0x7EF8, 0xA3);
    assert_eq!(nes.bus.read_access(0x7F10), 0);
}

// ---------------------------------------------------------------------- save states

#[test]
fn save_state_restores_the_registers_and_the_ram() {
    let mut nes = console(M80);
    for (addr, value) in
        [(0x7EFA, 5), (0x7EFC, 6), (0x7EFE, 7), (0x7EF6, 1), (0x7EF3, 0x33), (0x7EF8, 0xA3), (0x7F05, 0x99)]
    {
        write(&mut nes, addr, value);
    }
    let state = nes.save_state();
    for (addr, value) in [(0x7F05, 0), (0x7EFA, 1), (0x7EFC, 2), (0x7EFE, 3), (0x7EF6, 0), (0x7EF3, 0), (0x7EF8, 0)] {
        write(&mut nes, addr, value);
    }
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [5, 6, 7, 31]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 0x33, 6, 7]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    assert_eq!(nes.bus.read_access(0x7F05), 0x99, "the RAM, enabled");
}

#[test]
fn restore_refuses_states_the_board_cannot_reach() {
    let state = |prg_banks, vertical, ram_len| MapperSnapshot::X1005 {
        state: X1005State { prg_banks, chr_banks: [0; 6], vertical, ram_enabled: false, ram: vec![0; ram_len] },
        chr_ram: None,
    };
    let mut nes = console(M80);
    assert!(nes.bus.mapper.restore(&state([3, 4, 0x3F], true, RAM_LEN)).is_ok());
    for bad in [state([0x40, 4, 5], false, RAM_LEN), state([3, 4, 5], false, 127)] {
        assert!(matches!(nes.bus.mapper.restore(&bad), Err(MapperError::StateMismatch)), "{bad:?}");
    }
    // Mapper 207 has no mirroring register.
    let mut nes = console(M207);
    assert!(nes.bus.mapper.restore(&state([3, 4, 5], false, RAM_LEN)).is_ok());
    assert!(matches!(nes.bus.mapper.restore(&state([3, 4, 5], true, RAM_LEN)), Err(MapperError::StateMismatch)));
}

// ---------------------------------------------------------------------- rendering

fn poke(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
}

/// A program that keeps rewriting the CHR banks (on mapper 207 the nametables with them), the
/// mirroring, the PRG banks, the pattern tables and the sprite size through $2000, with
/// background and sprites on, so that the writes land anywhere in the lines. It scrolls too,
/// so that the mirroring shows.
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
        0x8D, 0x73, 0x7E, 0x49, 0x96, // STA $7E73 EOR #$96
        0x8D, 0xF1, 0x7E, 0x4A, // STA $7EF1 LSR A
        0x8D, 0xF6, 0x7E, 0x8A, // STA $7EF6 TXA        ; mirroring
        0x8D, 0xFA, 0x7E, 0x0A, // STA $7EFA ASL A
        0x8D, 0xFD, 0x7E, // STA $7EFD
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
    for h in [M80, M207] {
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
        assert!(board(&fast).state().chr_banks != [0, 2, 4, 5, 6, 7], "{h:?}: the loop ran");
    }
}
