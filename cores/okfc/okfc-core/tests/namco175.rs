//! Mapper 210 (Namco 175 and 340): PRG and CHR bank switching, the bits each register keeps,
//! the fixed bank, the address decoding (the Namco 163's other registers reach nothing), the
//! 340's mirroring in $E000 and the 175's from the header, the 175's PRG-RAM write enable and
//! its mirrored 2 KiB, the 340 without PRG-RAM, submapper 0's choice of chip, header checks, save
//! states, and mid-frame switches of the CHR banks and the mirroring rendered in batches like
//! dot by dot, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::{Mapper, Nametable};

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// NES 2.0 mapper 210 image of `submapper`, with the header's flags 6 bits `flags6` (bit 0
/// vertical, bit 1 battery, bit 3 four-screen) and byte 10 `ram` (PRG-RAM and PRG-NVRAM
/// sizes).
fn image(submapper: u8, flags6: u8, ram: u8, prg: &[u8], chr: &[u8]) -> Vec<u8> {
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, 0x20 | flags6, 0xD8, submapper << 4, 0, ram, 0];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

/// The same with an iNES 1.0 header.
fn ines_image(flags6: u8, prg: &[u8], chr: &[u8]) -> Vec<u8> {
    let mut img = image(0, flags6, 0, prg, chr);
    img[7] = 0xD0;
    img
}

fn console(img: &[u8]) -> Nes {
    Nes::new(&Cartridge::from_bytes(img).unwrap()).unwrap()
}

/// A Namco 340 (submapper 2); the header says vertical mirroring, which the board ignores.
fn n340(prg: &[u8], chr: &[u8]) -> Nes {
    console(&image(2, 0x01, 0, prg, chr))
}

/// A Namco 175 (submapper 1) wired for `mirroring`, without PRG-RAM.
fn n175(mirroring: Mirroring, prg: &[u8], chr: &[u8]) -> Nes {
    console(&image(1, u8::from(mirroring == Mirroring::Vertical), 0, prg, chr))
}

/// `banks` 8 KiB banks, each starting with its number followed by a routine `INC $0300+bank;
/// RTS` at offset 1, and holding its number at $1FF0 too. The last bank, fixed at $E000, holds
/// `code` at $E000 and vectors: reset to $E000, NMI and IRQ to an RTI placed after `code`.
fn prg(banks: usize, code: &[u8]) -> Vec<u8> {
    let rti = 0xE000 + code.len() as u16;
    let mut prg = vec![0xEA; banks * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        bank[..5].copy_from_slice(&[b as u8, 0xEE, b as u8, 0x03, 0x60]);
        bank[0x1FF0] = b as u8;
    }
    let fixed = &mut prg[(banks - 1) * 0x2000..];
    fixed[..code.len()].copy_from_slice(code);
    fixed[usize::from(rti) - 0xE000] = 0x40;
    let [lo, hi] = rti.to_le_bytes();
    fixed[0x1FFA..].copy_from_slice(&[lo, hi, 0x00, 0xE0, lo, hi]);
    prg
}

/// `banks` 1 KiB CHR-ROM banks, each holding its number at its start and a pattern of its own
/// elsewhere.
fn chr(banks: usize) -> Vec<u8> {
    (0..banks * 0x400)
        .map(|i| {
            let bank = i / 0x400;
            match i % 0x400 {
                0 => bank as u8,
                _ => (i as u32).wrapping_mul(37) as u8 ^ (bank as u8).wrapping_mul(11),
            }
        })
        .collect()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

/// A CPU read as the CPU makes it, open bus included.
fn read(nes: &mut Nes, addr: u16) -> u8 {
    nes.bus.read_access(addr)
}

/// The PRG bank markers at $8000, $A000 and $C000, and at $FFF0 (the fixed bank, whose start
/// holds code).
fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xFFF0].map(|a| nes.bus.peek(a))
}

/// The 1 KiB CHR bank shown in each window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|w| nes.bus.mapper.ppu_peek(w as u16 * 0x400))
}

/// The CIRAM pages of the four nametables.
fn nametables(m: &Mapper) -> [u8; 4] {
    std::array::from_fn(|t| match m.nametable(t as u16) {
        Nametable::Ciram(page) => page,
        Nametable::Board => panic!("nametable {t} on the board"),
    })
}

#[test]
fn registers_select_the_banks() {
    // 512 KiB of PRG-ROM and 256 KiB of CHR-ROM: every bank bit counts.
    let mut nes = n340(&prg(64, &[]), &chr(256));
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (210, "Namco 340"));
    assert_eq!(prg_windows(&nes), [0, 1, 2, 63], "power-on PRG banks");
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on CHR banks");
    // Each register spans $800 bytes; the PRG registers keep bits 0-5.
    write(&mut nes, 0xE000, 0x3E);
    write(&mut nes, 0xEFFF, 0x25);
    write(&mut nes, 0xF123, 0xEA);
    assert_eq!(prg_windows(&nes), [62, 37, 42, 63]);
    write(&mut nes, 0xE7FF, 0xC9);
    assert_eq!(prg_windows(&nes), [9, 37, 42, 63]);
    // The CHR registers keep all eight bits.
    let values = [0xFF, 0x80, 0x41, 0x00, 0x7F, 0xC3, 0x10, 0xFE];
    for (w, value) in values.into_iter().enumerate() {
        write(&mut nes, 0x8000 + 0x800 * w as u16 + [0, 0x7FF, 0x123][w % 3], value);
    }
    assert_eq!(chr_windows(&nes), values);
    assert_eq!(nes.bus.mapper.chr_view().read(0x1C00), 0xFE, "the batched renderer's view");
    assert!(!nes.bus.mapper.irq_line());

    // Smaller images keep as many bits as they need: 128 KiB of either.
    let mut small = n340(&prg(16, &[]), &chr(128));
    write(&mut small, 0xE000, 0x1D);
    write(&mut small, 0x8800, 0x85);
    assert_eq!(prg_windows(&small), [13, 1, 2, 15]);
    assert_eq!(chr_windows(&small)[1], 5);
}

#[test]
fn the_340_selects_the_mirroring_in_e000() {
    let mut nes = n340(&prg(8, &[]), &chr(32));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenLow, "power-on");
    let layouts = [
        (Mirroring::SingleScreenLow, [0, 0, 0, 0]),
        (Mirroring::Vertical, [0, 1, 0, 1]),
        (Mirroring::SingleScreenHigh, [1, 1, 1, 1]),
        (Mirroring::Horizontal, [0, 0, 1, 1]),
    ];
    for (bits, (mirroring, pages)) in (0u8..).zip(layouts) {
        write(&mut nes, 0xE456, bits << 6 | 5);
        assert_eq!(nes.bus.mapper.mirroring(), mirroring, "bits {bits}");
        assert_eq!(nametables(&nes.bus.mapper), pages, "bits {bits}");
        assert_eq!(prg_windows(&nes)[0], 5, "bits {bits}");
    }
    // Bits 6-7 of $E800 and $F000 do not, nor the Namco 163's nametable registers.
    for addr in [0xE800, 0xF000, 0xC000, 0xC800, 0xD000, 0xD800] {
        write(&mut nes, addr, 0x01);
    }
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    // Nor does the header's mirroring bit.
    let mut nes = console(&image(2, 0x00, 0, &prg(8, &[]), &chr(32)));
    write(&mut nes, 0xE000, 0x40);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
}

#[test]
fn the_175_keeps_the_mirroring_of_the_header() {
    for mirroring in [Mirroring::Horizontal, Mirroring::Vertical] {
        let mut nes = n175(mirroring, &prg(8, &[]), &chr(32));
        assert_eq!(nes.bus.mapper.name(), "Namco 175");
        assert_eq!(nes.bus.mapper.mirroring(), mirroring);
        for bits in 0..4 {
            write(&mut nes, 0xE000, bits << 6 | 3);
            assert_eq!(nes.bus.mapper.mirroring(), mirroring, "bits {bits}");
            assert_eq!(prg_windows(&nes)[0], 3, "bits {bits}");
        }
    }
}

#[test]
fn prg_ram_of_the_175_takes_writes_while_c000_bit_0_is_set() {
    // 8 KiB, battery-backed, like Splatterworld's.
    let mut nes = console(&image(1, 0x03, 0x70, &prg(8, &[]), &chr(32)));
    // Write-protected at power-on: writes are lost, and reads show the RAM, not open bus.
    let before = read(&mut nes, 0x6123);
    nes.bus.open_bus = !before;
    write(&mut nes, 0x6123, !before);
    assert_eq!(read(&mut nes, 0x6123), before);
    write(&mut nes, 0xC000, 0x01);
    write(&mut nes, 0x6123, 0x42);
    write(&mut nes, 0x7FFF, 0x24);
    assert_eq!((read(&mut nes, 0x6123), read(&mut nes, 0x7FFF)), (0x42, 0x24));
    // Only bit 0 counts, anywhere in $C000-$C7FF; $C800-$DFFF hold no register. Family Circuit
    // '91 reads its save while the bit is clear.
    write(&mut nes, 0xC7FF, 0xFE);
    nes.bus.open_bus = 0x60;
    write(&mut nes, 0x6123, 0x99);
    write(&mut nes, 0x7FFF, 0x99);
    assert_eq!((read(&mut nes, 0x6123), read(&mut nes, 0x7FFF)), (0x42, 0x24));
    assert_eq!(nes.bus.peek(0x6123), 0x42, "the debugger's view");
    write(&mut nes, 0xC400, 0x01);
    write(&mut nes, 0xC800, 0x00);
    write(&mut nes, 0xD000, 0x00);
    write(&mut nes, 0x7FFF, 0x5A);
    assert_eq!((read(&mut nes, 0x6123), read(&mut nes, 0x7FFF)), (0x42, 0x5A));
    // The battery keeps all of it.
    assert_eq!(nes.bus.mapper.battery_prg_ram(0x2000), 0..0x2000);
    assert_eq!(nes.battery_ram().len(), 0x2000);

    // 2 KiB, like Family Circuit '91's: mirrored through $6000-$7FFF, write-protected or not.
    let mut nes = console(&image(1, 0x03, 0x50, &prg(8, &[]), &chr(32)));
    write(&mut nes, 0xC000, 0x01);
    write(&mut nes, 0x6005, 0x5A);
    write(&mut nes, 0x7FFF, 0xA5);
    write(&mut nes, 0xC000, 0x00);
    nes.bus.open_bus = 0x60;
    for addr in [0x6805, 0x7005, 0x7805] {
        assert_eq!(read(&mut nes, addr), 0x5A, "${addr:04X}");
    }
    assert_eq!(read(&mut nes, 0x67FF), 0xA5);
    assert_eq!(nes.battery_ram().len(), 0x800);

    // Without PRG-RAM: open bus either way.
    let mut nes = n175(Mirroring::Vertical, &prg(8, &[]), &chr(32));
    for value in [0x01, 0x00] {
        write(&mut nes, 0xC000, value);
        write(&mut nes, 0x6000, 0x42);
        nes.bus.open_bus = 0x60;
        assert_eq!(read(&mut nes, 0x6000), 0x60, "$C000 = ${value:02X}");
    }
}

/// Family Circuit '91's power-on check of its save: it reads the signature at $7F80 with the
/// write enable clear and erases the save if it differs, enabling writes only for that.
#[test]
fn a_battery_save_survives_the_175s_power_on_check() {
    let signature = *b"KNIGHT";
    const OK: u16 = 0xE01F;
    let [lo, hi] = OK.to_le_bytes();
    let mut code = vec![0xA2, 0x00]; // LDX #$00
    code.extend([0xBD, 0x80, 0x7F, 0xDD, 0x00, 0xE1, 0xD0, 0x08]); // LDA $7F80,X CMP $E100,X BNE erase
    code.extend([0xE8, 0xE0, 0x06, 0xD0, 0xF3]); // INX CPX #$06 BNE
    code.extend([0x4C, lo, hi]); // JMP ok
    code.extend([0xA9, 0x01, 0x8D, 0x00, 0xC0]); // erase: LDA #$01 STA $C000
    code.extend([0xA9, 0x00, 0x8D, 0x90, 0x7F]); // LDA #$00 STA $7F90
    code.extend([0x8D, 0x00, 0xC0]); // STA $C000
    assert_eq!(0xE000 + code.len() as u16, OK);
    code.extend([0x4C, lo, hi]); // ok: JMP ok
    let mut p = prg(8, &code);
    p[0xE100..0xE106].copy_from_slice(&signature);
    let mut nes = console(&image(1, 0x03, 0x50, &p, &chr(32)));
    // The battery's contents, as the window loads them from the .sav file.
    let mut save = vec![0; 0x800];
    save[0x780..0x786].copy_from_slice(&signature);
    save[0x790] = 0xC1;
    nes.load_battery_ram(&save);
    for _ in 0..200 {
        nes.step();
    }
    assert_eq!(nes.cpu.pc, OK, "the check did not finish");
    let ram = nes.battery_ram();
    assert_eq!(ram[0x780..0x791], save[0x780..0x791], "the signature and the name");
    assert!(ram == save, "the rest of the save changed");
}

#[test]
fn the_340_has_no_prg_ram_whatever_the_header_says() {
    // A NES 2.0 header that gives 8 KiB of battery-backed PRG-RAM anyway.
    let mut nes = console(&image(2, 0x03, 0x70, &prg(8, &[]), &chr(32)));
    assert_eq!(nes.bus.mapper.name(), "Namco 340");
    for value in [0x01, 0xFF] {
        write(&mut nes, 0xC000, value);
        write(&mut nes, 0x6000, 0x42);
        nes.bus.open_bus = 0x60;
        assert_eq!(read(&mut nes, 0x6000), 0x60, "$C000 = ${value:02X}");
    }
    assert_eq!(nes.bus.mapper.battery_prg_ram(0x2000), 0..0);
    assert!(nes.battery_ram().is_empty());
}

#[test]
fn the_namco_163s_other_registers_reach_nothing() {
    for submapper in [1, 2] {
        let mut nes = console(&image(submapper, 0x01, 0x07, &prg(16, &[]), &chr(64)));
        write(&mut nes, 0xC000, 0x01);
        write(&mut nes, 0x6000, 0x33);
        write(&mut nes, 0xE000, 0x45);
        write(&mut nes, 0xE800, 0x06);
        write(&mut nes, 0xF000, 0x07);
        for w in 0..8u16 {
            write(&mut nes, 0x8000 + 0x800 * w, 0x30 + w as u8);
        }
        let before = (prg_windows(&nes), chr_windows(&nes), nes.bus.mapper.mirroring(), nes.bus.peek(0x6000));
        // The sound and IRQ ports, the nametable registers and the write protection.
        for addr in [0x4800, 0x4FFF, 0x5000, 0x5800, 0x5FFF, 0xC800, 0xD000, 0xD800, 0xDFFF, 0xF800, 0xFFFF] {
            write(&mut nes, addr, 0xE0);
        }
        let after = (prg_windows(&nes), chr_windows(&nes), nes.bus.mapper.mirroring(), nes.bus.peek(0x6000));
        assert_eq!(after, before, "submapper {submapper}");
        assert!(!nes.bus.mapper.irq_line(), "submapper {submapper}");
    }
}

#[test]
fn submapper_0_picks_the_chip_from_the_header() {
    let name = |img: &[u8]| console(img).bus.mapper.name();
    let (p, c) = (prg(8, &[]), chr(32));
    // NES 2.0: PRG-RAM or PRG-NVRAM in the header makes it a 175.
    assert_eq!(name(&image(0, 0x00, 0x00, &p, &c)), "Namco 340");
    assert_eq!(name(&image(0, 0x00, 0x07, &p, &c)), "Namco 175");
    assert_eq!(name(&image(0, 0x02, 0x50, &p, &c)), "Namco 175");
    // iNES 1.0: the battery flag does; the 340 then has no PRG-RAM, although such headers
    // always give 8 KiB.
    assert_eq!(name(&ines_image(0x02, &p, &c)), "Namco 175");
    let mut nes = console(&ines_image(0x00, &p, &c));
    assert_eq!(nes.bus.mapper.name(), "Namco 340");
    write(&mut nes, 0x6000, 0x42);
    nes.bus.open_bus = 0x60;
    assert_eq!(read(&mut nes, 0x6000), 0x60);
}

#[test]
fn unsupported_headers_are_rejected() {
    let error = |img: &[u8]| Mapper::new(&Cartridge::from_bytes(img).unwrap()).unwrap_err().to_string();
    let (p, c) = (prg(8, &[]), chr(32));
    assert!(error(&image(3, 0x01, 0, &p, &c)).contains("submapper"));
    // PRG-ROM up to 512 KiB, CHR up to 256 KiB.
    assert!(error(&image(2, 0x01, 0, &vec![0; 0x100000], &c)).contains("PRG-ROM"));
    assert!(error(&image(2, 0x01, 0, &p, &chr(512))).contains("CHR"));
    // The 175 is wired for horizontal or vertical mirroring, and takes at most 8 KiB of
    // PRG-RAM; the 340 ignores both.
    assert!(error(&image(1, 0x08, 0, &p, &c)).contains("mirroring"));
    assert!(error(&image(1, 0x01, 0x08, &p, &c)).contains("PRG-RAM"));
    assert!(Mapper::new(&Cartridge::from_bytes(&image(2, 0x08, 0x08, &p, &c)).unwrap()).is_ok());
}

#[test]
fn save_state_restores_the_registers() {
    let mut nes = console(&image(2, 0x01, 0, &prg(16, &[]), &chr(64)));
    for w in 0..8u16 {
        write(&mut nes, 0x8000 + 0x800 * w, 0x20 + 3 * w as u8);
    }
    write(&mut nes, 0xE000, 0xC3);
    write(&mut nes, 0xE800, 0x04);
    write(&mut nes, 0xF000, 0x05);
    let state = nes.save_state();
    for addr in [0x8000, 0x9800, 0xB800, 0xE000, 0xE800, 0xF000] {
        write(&mut nes, addr, 0x0C);
    }
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenLow);
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [3, 4, 5, 15]);
    assert_eq!(chr_windows(&nes), [0x20, 0x23, 0x26, 0x29, 0x2C, 0x2F, 0x32, 0x35]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    assert_eq!(nes.bus.read_access(0xA001), 0xEE, "PRG mapping restored");
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 1, 2, 15]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);

    // The 175's PRG-RAM write enable.
    let mut nes = console(&image(1, 0x01, 0x07, &prg(16, &[]), &chr(64)));
    write(&mut nes, 0xC000, 0x01);
    write(&mut nes, 0x6010, 0x77);
    let state = nes.save_state();
    write(&mut nes, 0xC000, 0x00);
    nes.load_state(&state).unwrap();
    write(&mut nes, 0x6011, 0x78);
    assert_eq!((read(&mut nes, 0x6010), read(&mut nes, 0x6011)), (0x77, 0x78));
    nes.power_on();
    write(&mut nes, 0x6010, 0x11);
    // Without a battery the RAM forgets 0x77; 0x11 would mean a missing write protection.
    assert_eq!(read(&mut nes, 0x6010), 0, "write-protected at power-on");
}

/// A program at $E000 that, for each bank X below `banks - 3`, selects X at $8000, X + 1 at
/// $A000 and X + 2 at $C000, stores the markers of the three at $0320+X, $0340+X and $0380+X,
/// calls the routine of each (which counts at $0300+bank) and stores the CHR marker of PPU
/// $1C00 after selecting 1 KiB CHR bank X there, read through $2007, at $0360+X. It ends looping
/// at the address it returns.
fn walk(banks: usize) -> (Vec<u8>, u16) {
    let mut a = Vec::new();
    let here = |a: &Vec<u8>| 0xE000 + a.len() as u16;
    let branch = |a: &mut Vec<u8>, op: u8, target: u16| {
        let next = 0xE000 + a.len() as u16 + 2;
        a.extend([op, target.wrapping_sub(next) as u8]);
    };
    a.extend([0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.extend([0xA9, 0x00, 0x8D, 0x00, 0x20, 0x8D, 0x01, 0x20]);
    for _ in 0..2 {
        let vbl = here(&a);
        a.extend([0x2C, 0x02, 0x20]); // BIT $2002
        branch(&mut a, BPL, vbl);
    }
    a.extend([0xA2, 0x00]); // LDX #$00
    let step = here(&a);
    a.extend([0x8E, 0x00, 0xE0, 0xE8, 0x8E, 0x00, 0xE8, 0xE8, 0x8E, 0x00, 0xF0, 0xCA, 0xCA]); // X, X+1, X+2
    a.extend([0xAD, 0x00, 0x80, 0x9D, 0x20, 0x03]); // LDA $8000 STA $0320,X
    a.extend([0xAD, 0x00, 0xA0, 0x9D, 0x40, 0x03]); // LDA $A000 STA $0340,X
    a.extend([0xAD, 0x00, 0xC0, 0x9D, 0x80, 0x03]); // LDA $C000 STA $0380,X
    a.extend([0x20, 0x01, 0x80, 0x20, 0x01, 0xA0, 0x20, 0x01, 0xC0]); // JSR $8001 $A001 $C001
    a.extend([0x8E, 0x00, 0xB8]); // STX $B800: CHR bank X at PPU $1C00
    a.extend([0xA9, 0x1C, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]); // PPU address $1C00
    a.extend([0xAD, 0x07, 0x20, 0xAD, 0x07, 0x20, 0x9D, 0x60, 0x03]); // LDA $2007 x2 STA $0360,X
    a.extend([0xE8, 0xE0, banks as u8 - 3]); // INX CPX #banks-3
    branch(&mut a, BNE, step);
    let end = here(&a);
    let [lo, hi] = end.to_le_bytes();
    a.extend([0x4C, lo, hi]);
    (prg(banks, &a), end)
}

#[test]
fn program_switches_banks_and_runs_them() {
    const BANKS: usize = 16;
    let (prg, end) = walk(BANKS);
    for submapper in [1, 2] {
        let mut nes = console(&image(submapper, 0x01, 0, &prg, &chr(32)));
        for _ in 0..100_000 {
            if nes.cpu.pc == end {
                break;
            }
            nes.step();
        }
        assert_eq!(nes.cpu.pc, end, "submapper {submapper}: program did not finish");
        let last = BANKS as u16 - 3;
        for b in 0..last {
            let markers = [0x0320, 0x0340, 0x0380, 0x0360].map(|a| nes.bus.peek(a + b));
            assert_eq!(markers, [b as u8, b as u8 + 1, b as u8 + 2, b as u8], "submapper {submapper}: X = {b}");
        }
        // Bank b's routine ran from $8000 when X = b, from $A000 when X + 1 = b and from $C000
        // when X + 2 = b.
        let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
        let expected: Vec<u8> =
            (0..BANKS as u16).map(|b| (0..3).filter(|&k| (k..last + k).contains(&b)).count() as u8).collect();
        assert_eq!(counts, expected, "submapper {submapper}");
    }
}

// ---------------------------------------------------------------------- rendering

const RED: u8 = 0x16;
const GREEN: u8 = 0x2A;

/// A program that fills CIRAM page 0 with tile $00 in palette 0 (red) and page 1 with tile
/// $FF in palette 3 (green), scrolls by half a screen so that under vertical mirroring the left
/// half shows nametable $2000 and the right half $2400, turns the background on (from the
/// pattern table that `ctrl`, written to $2000, selects) and sprites off, and then writes the
/// registers from a table in a loop of varying length, so that the switches land anywhere in
/// the lines. Every fourth write goes to $E000, with PRG bank 0-3 at $8000 (which changes the
/// routine the loop calls, counting at $0300+bank) and each mirroring in turn on the 340; the
/// others go round the CHR banks.
fn render_program(ctrl: u8) -> Vec<u8> {
    let mut a = Vec::new();
    let here = |a: &Vec<u8>| 0xE000 + a.len() as u16;
    let branch = |a: &mut Vec<u8>, op: u8, target: u16| {
        let next = 0xE000 + a.len() as u16 + 2;
        a.extend([op, target.wrapping_sub(next) as u8]);
    };
    a.extend([0x78, 0xD8, 0xA2, 0xFF, 0x9A]);
    a.extend([0xA9, 0x00, 0x8D, 0x00, 0x20, 0x8D, 0x01, 0x20]);
    for _ in 0..2 {
        let vbl = here(&a);
        a.extend([0x2C, 0x02, 0x20]);
        branch(&mut a, BPL, vbl);
    }
    // 32 bytes from $FC00 to the palettes.
    a.extend([0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, 0xA2, 0x00]);
    let copy = here(&a);
    a.extend([0xBD, 0x00, 0xFC, 0x8D, 0x07, 0x20, 0xE8, 0xE0, 0x20]);
    branch(&mut a, BNE, copy);
    // Vertical mirroring on the 340 ($2000 is page 0, $2400 page 1), PRG bank 0.
    a.extend([0xA9, 0x40, 0x8D, 0x00, 0xE0]);
    for (nametable, fill) in [(0x24u8, 0xFFu8), (0x20, 0x00)] {
        a.extend([0xA9, nametable, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]);
        a.extend([0xA9, fill, 0xA2, 0x00, 0xA0, 0x04]);
        let fill = here(&a);
        a.extend([0x8D, 0x07, 0x20, 0xE8]);
        branch(&mut a, BNE, fill);
        a.push(0x88);
        branch(&mut a, BNE, fill);
    }
    a.extend([0xA9, 0x80, 0x8D, 0x05, 0x20, 0xA9, 0x00, 0x8D, 0x05, 0x20, 0xA9, ctrl, 0x8D, 0x00, 0x20]);
    a.extend([0xA9, 0x0A, 0x8D, 0x01, 0x20]);
    let main = here(&a);
    // INX TXA AND #$1F TAY: the next entry of the tables at $FD00 (register low bytes), $FD20
    // (high bytes) and $FD40 (values), written with STA ($00),Y.
    a.extend([0xE8, 0x8A, 0x29, 0x1F, 0xA8]);
    a.extend([0xB9, 0x00, 0xFD, 0x85, 0x00, 0xB9, 0x20, 0xFD, 0x85, 0x01]); // pointer
    a.extend([0xB9, 0x40, 0xFD, 0xA0, 0x00, 0x91, 0x00]); // LDA $FD40,Y LDY #0 STA ($00),Y
    a.extend([0x20, 0x01, 0x80]); // JSR $8001
    a.extend([0x8A, 0x29, 0x1F, 0xA8, 0xC8]); // TXA AND #$1F TAY INY: wait 1-32 rounds
    let delay = here(&a);
    a.push(0x88);
    branch(&mut a, BNE, delay);
    let [lo, hi] = main.to_le_bytes();
    a.extend([0x4C, lo, hi]);

    let mut prg = prg(8, &a);
    let fixed = &mut prg[7 * 0x2000..];
    for p in 0..8 {
        let color = if p % 4 == 3 { GREEN } else { RED };
        fixed[0x1C00 + 4 * p..][..4].copy_from_slice(&[0x0F, color, color, color]);
    }
    for i in 0..32u8 {
        let (reg, value) = if i % 4 == 0 {
            let k = i / 4 % 4;
            (0xE000, k << 6 | k)
        } else {
            let window = u16::from(i - i / 4 - 1) % 8;
            (0x8000 + 0x800 * window, i.wrapping_mul(7) ^ i >> 2)
        };
        let [lo, hi] = u16::to_le_bytes(reg);
        let i = usize::from(i);
        (fixed[0x1D00 + i], fixed[0x1D20 + i], fixed[0x1D40 + i]) = (lo, hi, value);
    }
    prg
}

/// Run `cart` with the batched PPU, dot by dot, and caught up at every dot; the pictures and
/// the states must match. Returns the batched console.
fn render_like_dot_by_dot(cart: &Cartridge, what: &str) -> Nes {
    let mut fast = Nes::new(cart).unwrap();
    let mut dots = Nes::new(cart).unwrap();
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switches the CHR banks or the mirroring without
    // catching the PPU up first would show here.
    let mut lockstep = Nes::new(cart).unwrap();
    lockstep.bus.set_ppu_lockstep(true);
    for frame in 0..8 {
        fast.run_frame();
        dots.run_frame();
        lockstep.run_frame();
        // $2002 reads may leave the batched PPU behind (it catches up when that matters).
        fast.bus.sync_ppu();
        dots.bus.sync_ppu();
        assert!(fast.frame_buffer() == dots.frame_buffer(), "{what}: frame {frame}: pixels differ (dots)");
        assert!(fast.frame_buffer() == lockstep.frame_buffer(), "{what}: frame {frame}: pixels differ (lockstep)");
        assert!(fast.save_state() == dots.save_state(), "{what}: frame {frame}: state differs");
    }
    fast
}

#[test]
fn mid_frame_switches_render_like_dot_by_dot() {
    for submapper in [2, 1] {
        for ctrl in [0x00, 0x10] {
            let what = format!("submapper {submapper}, $2000 = {ctrl:#04x}");
            let img = image(submapper, 0x01, 0, &render_program(ctrl), &chr(32));
            let nes = render_like_dot_by_dot(&Cartridge::from_bytes(&img).unwrap(), &what);
            for b in 0..4 {
                assert!(nes.bus.peek(0x0300 + b) != 0, "{what}: the loop ran in bank {b}");
            }
            // Which pages each line shows: red (page 0), green (page 1) or both.
            let lines: Vec<(bool, bool)> = nes
                .frame_buffer()
                .chunks(256)
                .map(|l| (l.iter().any(|&p| p as u8 & 0x3F == RED), l.iter().any(|&p| p as u8 & 0x3F == GREEN)))
                .collect();
            let count = |kind: (bool, bool)| lines.iter().filter(|&&l| l == kind).count();
            if submapper == 2 {
                // One-screen page 0 or horizontal, one-screen page 1, and vertical.
                assert!(count((true, false)) > 10, "{what}: few page 0 lines");
                assert!(count((false, true)) > 10, "{what}: few page 1 lines");
                assert!(count((true, true)) > 10, "{what}: few lines of both");
            } else {
                // The 175 stays vertical.
                assert!(count((true, true)) > 200, "{what}: few lines of both");
                assert_eq!(count((false, true)), 0, "{what}: lines of page 1 alone");
            }
        }
    }
}
