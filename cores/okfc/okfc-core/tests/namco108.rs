//! Mappers 206, 88, 154, 76 and 95 (Namco 108): PRG and CHR bank switching, the bits each
//! register keeps, the fixed banks, the address decoding, mapper 88's CHR halves, mapper 76's
//! 2 KiB CHR banks, submapper 1's unbanked PRG, the mirroring from the header, mapper 154's
//! one-screen page, mapper 95's nametables from the CHR banks, header checks, CHR-RAM, save
//! states, and mid-frame switches of the CHR banks (and of mapper 154's page and mapper 95's
//! nametables) rendered in batches like dot by dot, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::{Mapper, Nametable};

const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;

/// NES 2.0 image of `mapper` and `submapper`, with the header's mirroring bits `flags6`
/// (bit 0 vertical, bit 3 four-screen). Without `chr`, the board has 32 KiB of CHR-RAM.
fn image(mapper: u16, submapper: u8, flags6: u8, prg: &[u8], chr: &[u8]) -> Vec<u8> {
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let (flags6, flags7) = ((mapper as u8 & 0x0F) << 4 | flags6, mapper as u8 & 0xF0 | 0x08);
    let chr_ram = if chr.is_empty() { 0x09 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, flags6, flags7, submapper << 4, 0, 0, chr_ram];
    img.extend_from_slice(&[0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

/// Mapper 206, submapper 0, vertical mirroring.
fn cart(prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(206, 0, 0x01, prg, chr)).unwrap()
}

/// Mapper 88, vertical mirroring.
fn cart88(prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(88, 0, 0x01, prg, chr)).unwrap()
}

/// Mapper 76, vertical mirroring.
fn cart76(prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(76, 0, 0x01, prg, chr)).unwrap()
}

/// Mapper 95, with the header's mirroring bits `flags6` (which the board ignores).
fn cart95(flags6: u8, prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(95, 0, flags6, prg, chr)).unwrap()
}

/// Mapper 154, with the header's mirroring bits `flags6` (which the board ignores).
fn cart154(flags6: u8, prg: &[u8], chr: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(154, 0, flags6, prg, chr)).unwrap()
}

/// `banks` 8 KiB banks, each starting with its number followed by a routine `INC $0300+bank;
/// RTS` at offset 1. The last bank, fixed at $E000, holds `code` at $E000 and vectors: reset
/// to $E000, NMI and IRQ to an RTI placed after `code`.
fn prg(banks: usize, code: &[u8]) -> Vec<u8> {
    let rti = 0xE000 + code.len() as u16;
    let mut prg = vec![0xEA; banks * 0x2000];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        bank[..5].copy_from_slice(&[b as u8, 0xEE, b as u8, 0x03, 0x60]);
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

/// Write `value` to register `reg` (0-7) through $8000 and $8001.
fn set(nes: &mut Nes, reg: u8, value: u8) {
    write(nes, 0x8000, reg);
    write(nes, 0x8001, value);
}

/// The PRG bank markers at $8000, $A000 and $C000 (the last bank holds code at $E000).
fn prg_windows(nes: &Nes) -> [u8; 3] {
    [0x8000, 0xA000, 0xC000].map(|a| nes.bus.peek(a))
}

/// The 1 KiB CHR bank shown in each window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|w| nes.bus.mapper.ppu_peek(w as u16 * 0x400))
}

/// The CIRAM pages of the four nametables.
fn nametables(m: &Mapper) -> [u8; 4] {
    let pages = ppu_nametables(m);
    std::array::from_fn(|t| pages[t])
}

/// The CIRAM pages of the nametables at PPU A10-A12 0-7 ($2000-$3C00).
fn ppu_nametables(m: &Mapper) -> [u8; 8] {
    std::array::from_fn(|t| match m.nametable(t as u16) {
        Nametable::Ciram(page) => page,
        Nametable::Board => panic!("nametable {t} on the board"),
    })
}

#[test]
fn registers_select_the_banks() {
    let mut nes = Nes::new(&cart(&prg(16, &[]), &chr(64))).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (206, "Namco 108"));
    assert_eq!(prg_windows(&nes), [0, 1, 14], "power-on PRG banks");
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on CHR banks");
    set(&mut nes, 6, 5);
    set(&mut nes, 7, 9);
    assert_eq!(prg_windows(&nes), [5, 9, 14]);
    // R0 and R1 drop bit 0 of 1 KiB bank numbers; the 1 KiB banks keep all six bits.
    set(&mut nes, 0, 7);
    set(&mut nes, 1, 0x3E);
    for (reg, bank) in [(2, 0x21), (3, 0x12), (4, 0x3F), (5, 0x09)] {
        set(&mut nes, reg, bank);
    }
    assert_eq!(chr_windows(&nes), [6, 7, 0x3E, 0x3F, 0x21, 0x12, 0x3F, 0x09]);
    // PRG registers keep four bits, CHR registers six: bits above do not count.
    set(&mut nes, 7, 0xF3);
    set(&mut nes, 2, 0xC1);
    assert_eq!(prg_windows(&nes), [5, 3, 14]);
    assert_eq!(chr_windows(&nes)[4], 1);
    // The select register keeps three bits, and has no mode bits: $C0 | 6 still selects R6
    // without moving the fixed banks or swapping the pattern tables.
    set(&mut nes, 0xC6, 11);
    assert_eq!(prg_windows(&nes), [11, 3, 14]);
    assert_eq!(chr_windows(&nes)[..2], [6, 7]);
    assert!(!nes.bus.mapper.irq_line());
}

#[test]
fn registers_answer_only_in_8000_9fff() {
    let mut nes = Nes::new(&cart(&prg(16, &[]), &chr(64))).unwrap();
    // A0 picks the register; the rest of $8000-$9FFF mirrors them.
    write(&mut nes, 0x9FFE, 6);
    write(&mut nes, 0x8FF3, 8);
    write(&mut nes, 0x9124, 3);
    write(&mut nes, 0x9FFF, 0x30);
    assert_eq!(prg_windows(&nes)[0], 8);
    assert_eq!(chr_windows(&nes)[5], 0x30);
    // $A000-$FFFF (the MMC3's mirroring, PRG-RAM and IRQ registers) and $6000-$7FFF hold
    // none. The select register still points at R3.
    let before = (prg_windows(&nes), chr_windows(&nes), nes.bus.mapper.mirroring());
    for addr in [0xA000, 0xA001, 0xBFFE, 0xBFFF, 0xC000, 0xC001, 0xE000, 0xE001, 0xFFFF, 0x6000, 0x7FFF] {
        write(&mut nes, addr, 0x46);
    }
    assert_eq!((prg_windows(&nes), chr_windows(&nes), nes.bus.mapper.mirroring()), before);
    assert!(!nes.bus.mapper.irq_line());
    write(&mut nes, 0x8001, 0x31);
    assert_eq!(chr_windows(&nes)[5], 0x31);
}

#[test]
fn mapper_88_takes_the_1_kib_banks_from_the_second_64_kib() {
    let mut nes = Nes::new(&cart88(&prg(16, &[]), &chr(128))).unwrap();
    assert_eq!(nes.bus.mapper.number(), 88);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 0x44, 0x45, 0x46, 0x47], "power-on CHR banks");
    set(&mut nes, 0, 0x3F);
    set(&mut nes, 1, 0x7F);
    for (reg, bank) in [(2, 0x00), (3, 0x3F), (4, 0x40), (5, 0xD5)] {
        set(&mut nes, reg, bank);
    }
    assert_eq!(chr_windows(&nes), [0x3E, 0x3F, 0x3E, 0x3F, 0x40, 0x7F, 0x40, 0x55]);
    // PRG banking is mapper 206's.
    set(&mut nes, 6, 13);
    assert_eq!(prg_windows(&nes), [13, 1, 14]);
    // With 64 KiB of CHR or less, it is mapper 206.
    let mut small = Nes::new(&cart88(&prg(16, &[]), &chr(64))).unwrap();
    set(&mut small, 2, 0x05);
    set(&mut small, 1, 0x3B);
    assert_eq!(chr_windows(&small)[2..5], [0x3A, 0x3B, 0x05]);
}

#[test]
fn mapper_76_selects_2_kib_chr_banks_with_r2_to_r5() {
    let mut nes = Nes::new(&cart76(&prg(16, &[]), &chr(128))).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (76, "Namco 108 (2 KiB CHR banks)"));
    assert_eq!(chr_windows(&nes), [8, 9, 10, 11, 12, 13, 14, 15], "power-on CHR banks");
    // R2-R5 select 2 KiB banks at $0000, $0800, $1000 and $1800 with six bits, which reach
    // the last 2 KiB of 128 KiB; bits above do not count.
    for (reg, bank) in [(2, 0x3F), (3, 0x00), (4, 0x15), (5, 0xEA)] {
        set(&mut nes, reg, bank);
    }
    assert_eq!(chr_windows(&nes), [0x7E, 0x7F, 0x00, 0x01, 0x2A, 0x2B, 0x54, 0x55]);
    // R0 and R1 show nowhere.
    set(&mut nes, 0, 0x22);
    set(&mut nes, 1, 0x31);
    assert_eq!(chr_windows(&nes), [0x7E, 0x7F, 0x00, 0x01, 0x2A, 0x2B, 0x54, 0x55]);
    // PRG banking is mapper 206's; the select register keeps three bits.
    set(&mut nes, 6, 13);
    set(&mut nes, 0xC7, 0xF2);
    assert_eq!(prg_windows(&nes), [13, 2, 14]);
    assert!(!nes.bus.mapper.irq_line());
    // A save state keeps the banks; power-on restores the first layout.
    let state = nes.save_state();
    set(&mut nes, 3, 0x20);
    set(&mut nes, 6, 3);
    nes.load_state(&state).unwrap();
    assert_eq!(chr_windows(&nes), [0x7E, 0x7F, 0x00, 0x01, 0x2A, 0x2B, 0x54, 0x55]);
    assert_eq!(prg_windows(&nes), [13, 2, 14]);
    nes.power_on();
    assert_eq!(chr_windows(&nes), [8, 9, 10, 11, 12, 13, 14, 15]);
    // Smaller CHR keeps as many bank bits as it needs.
    let mut small = Nes::new(&cart76(&prg(16, &[]), &chr(32))).unwrap();
    set(&mut small, 5, 0x1B);
    assert_eq!(chr_windows(&small)[6..], [0x16, 0x17]);
}

#[test]
fn mapper_95_takes_the_nametables_from_the_chr_banks() {
    // The header's mirroring does not count: vertical, horizontal or four-screen.
    for flags6 in [0x01, 0x00, 0x08] {
        let mut nes = Nes::new(&cart95(flags6, &prg(16, &[]), &chr(32))).unwrap();
        let m = &nes.bus.mapper;
        assert_eq!((m.number(), m.name()), (95, "Namco 108 (CIRAM A10 from CHR A15)"));
        assert_eq!(m.mirroring(), Mirroring::SingleScreenLow, "power-on pages, flags6 {flags6:#04x}");
        assert_eq!(ppu_nametables(m), [0; 8]);
        // Bit 5 of R0 selects the page of $2000 and $2400, bit 5 of R1 that of $2800 and
        // $2C00, as for a pattern address with the same A10-A12; $3000-$3EFF takes its pages
        // from R2-R5. Bits 6 and 7 are not kept.
        set(&mut nes, 0, 0x20);
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::FourScreen, "pages 1, 1, 0, 0");
        assert_eq!(nametables(&nes.bus.mapper), [1, 1, 0, 0]);
        set(&mut nes, 1, 0x26);
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh);
        set(&mut nes, 0, 0xC4);
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
        for (reg, bank) in [(2, 0x20), (3, 0x01), (4, 0xFF), (5, 0xDF)] {
            set(&mut nes, reg, bank);
        }
        assert_eq!(ppu_nametables(&nes.bus.mapper), [0, 0, 1, 1, 1, 0, 1, 0]);
        // Through the PPU: $2C05 and $3805 on page 1, $3405 and $2405 on page 0.
        nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2C05, 0x5A);
        nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2405, 0xA5);
        let peek = |nes: &Nes, addr| nes.bus.ppu.peek_vram(&nes.bus.mapper, addr);
        assert_eq!([peek(&nes, 0x3805), peek(&nes, 0x3405)], [0x5A, 0xA5], "flags6 {flags6:#04x}");
        // CHR A15 does not reach 32 KiB of CHR-ROM: the banks are mapper 206's, without bit 5.
        assert_eq!(chr_windows(&nes), [4, 5, 6, 7, 0, 1, 0x1F, 0x1F]);
        // PRG banking is mapper 206's; $A000-$FFFF holds no register.
        set(&mut nes, 6, 13);
        set(&mut nes, 7, 0xF2);
        for addr in [0xA000, 0xA001, 0xC000, 0xE001] {
            write(&mut nes, addr, 0xFF);
        }
        assert_eq!(prg_windows(&nes), [13, 2, 14]);
        assert_eq!(nametables(&nes.bus.mapper), [0, 0, 1, 1]);
        assert!(!nes.bus.mapper.irq_line());
    }
    // 64 KiB of CHR take CHR A15 as the bank's bit 5 too.
    let mut nes = Nes::new(&cart95(0x00, &prg(16, &[]), &chr(64))).unwrap();
    set(&mut nes, 1, 0x26);
    set(&mut nes, 4, 0x3F);
    assert_eq!(chr_windows(&nes)[2..7], [0x26, 0x27, 4, 5, 0x3F]);
    assert_eq!(ppu_nametables(&nes.bus.mapper), [0, 0, 1, 1, 0, 0, 1, 0]);
}

#[test]
fn save_state_restores_the_nametables_of_mapper_95() {
    let mut nes = Nes::new(&cart95(0x00, &prg(16, &[]), &chr(32))).unwrap();
    set(&mut nes, 0, 0x26);
    set(&mut nes, 5, 0x2B);
    set(&mut nes, 6, 7);
    let state = nes.save_state();
    set(&mut nes, 0, 0x02);
    set(&mut nes, 1, 0x20);
    set(&mut nes, 5, 0x01);
    assert_eq!(ppu_nametables(&nes.bus.mapper), [0, 0, 1, 1, 0, 0, 0, 0]);
    nes.load_state(&state).unwrap();
    assert_eq!(ppu_nametables(&nes.bus.mapper), [1, 1, 0, 0, 0, 0, 0, 1], "pages restored");
    assert_eq!(chr_windows(&nes), [6, 7, 2, 3, 4, 5, 6, 0x0B]);
    assert_eq!(prg_windows(&nes), [7, 1, 14]);
    nes.power_on();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenLow, "power-on pages");
}

#[test]
fn submapper_1_does_not_bank_prg() {
    let img = image(206, 1, 0x00, &prg(4, &[]), &chr(32));
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!(nes.bus.mapper.name(), "Namco 108 (unbanked PRG)");
    assert_eq!(prg_windows(&nes), [0, 1, 2]);
    set(&mut nes, 6, 2);
    set(&mut nes, 7, 0);
    assert_eq!(prg_windows(&nes), [0, 1, 2], "R6 and R7 do nothing");
    set(&mut nes, 4, 0x1D);
    assert_eq!(chr_windows(&nes)[6], 0x1D, "CHR banks still switch");
    // Submapper 0 banks the same image.
    let mut banked = Nes::new(&cart(&prg(4, &[]), &chr(32))).unwrap();
    set(&mut banked, 6, 2);
    set(&mut banked, 7, 0);
    assert_eq!(prg_windows(&banked), [2, 0, 2]);
}

#[test]
fn mirroring_comes_from_the_header() {
    for (flags6, mirroring, pages) in [
        (0x00, Mirroring::Horizontal, [0, 0, 1, 1]),
        (0x01, Mirroring::Vertical, [0, 1, 0, 1]),
        (0x08, Mirroring::FourScreen, [0, 1, 2, 3]),
    ] {
        for mapper in [206, 88, 76] {
            let img = image(mapper, 0, flags6, &prg(8, &[]), &chr(64));
            let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
            assert_eq!(nes.bus.mapper.mirroring(), mirroring, "mapper {mapper}");
            assert_eq!(nametables(&nes.bus.mapper), pages, "mapper {mapper}");
            // No register changes it, whatever MMC3 games write to $A000.
            for (addr, value) in [(0x8000, 0xFF), (0x8001, 0xFF), (0xA000, 0x00), (0xA000, 0x01)] {
                write(&mut nes, addr, value);
            }
            assert_eq!(nes.bus.mapper.mirroring(), mirroring, "mapper {mapper}");
        }
    }
}

#[test]
fn mapper_154_selects_the_page_with_bit_6_of_every_write() {
    // The header's mirroring does not count: vertical, horizontal or four-screen.
    for flags6 in [0x01, 0x00, 0x08] {
        let mut nes = Nes::new(&cart154(flags6, &prg(16, &[]), &chr(128))).unwrap();
        let m = &nes.bus.mapper;
        assert_eq!((m.number(), m.name()), (154, "Namco 108 (CHR A16 from PPU A12, one-screen)"));
        assert_eq!(m.mirroring(), Mirroring::SingleScreenLow, "power-on page, flags6 {flags6:#04x}");
        assert_eq!(nametables(m), [0; 4]);
        // Bit 6 of a write anywhere in $8000-$FFFF selects the page, the 108's registers
        // included; the other bits do not count.
        for (addr, value, page) in [
            (0xC000, 0x40, 1),
            (0xA001, 0xBF, 0),
            (0xFFFF, 0x7F, 1),
            (0xE000, 0x00, 0),
            (0x9FFE, 0x46, 1),
            (0x8001, 0x05, 0),
            (0x8000, 0x47, 1),
            (0x8001, 0x41, 1),
            (0xBFFE, 0x80, 0),
        ] {
            write(&mut nes, addr, value);
            let pages = [page; 4];
            assert_eq!(nametables(&nes.bus.mapper), pages, "after {value:#04x} to {addr:#06x}");
        }
        // Bit 6 of the 108's register writes still selects R6 and bank 5 at $8000 and R7
        // and bank 1 at $A000 (the PRG registers keep four bits).
        assert_eq!(prg_windows(&nes), [5, 1, 14]);
        // $4020-$7FFF does not reach the latch.
        write(&mut nes, 0x8000, 0x40);
        for addr in [0x4020, 0x5000, 0x6000, 0x7FFF] {
            write(&mut nes, addr, 0x00);
        }
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh, "flags6 {flags6:#04x}");
    }
}

#[test]
fn mapper_154_banks_like_mapper_88() {
    let mut nes = Nes::new(&cart154(0x00, &prg(16, &[]), &chr(128))).unwrap();
    assert_eq!(prg_windows(&nes), [0, 1, 14], "power-on PRG banks");
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 0x44, 0x45, 0x46, 0x47], "power-on CHR banks");
    // With the page bit set in every write, as Devil Man writes them: the CHR registers keep
    // six bits, and the 1 KiB banks come from the second 64 KiB.
    set(&mut nes, 0x40, 0x7F);
    set(&mut nes, 0x41, 0x44);
    for (reg, bank) in [(2, 0x40), (3, 0x7F), (4, 0x41), (5, 0xD5)] {
        set(&mut nes, 0x40 | reg, bank);
    }
    set(&mut nes, 0x46, 0x4D);
    set(&mut nes, 0x47, 0x43);
    assert_eq!(chr_windows(&nes), [0x3E, 0x3F, 0x04, 0x05, 0x40, 0x7F, 0x41, 0x55]);
    assert_eq!(prg_windows(&nes), [13, 3, 14]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh);
    assert!(!nes.bus.mapper.irq_line());
}

#[test]
fn unsupported_headers_are_rejected() {
    // PRG-ROM: powers of two from 16 to 128 KiB.
    for units in [1usize, 2, 4, 8] {
        assert!(Mapper::new(&cart(&vec![0; units * 0x4000], &chr(8))).is_ok(), "{} KiB", units * 16);
        assert!(Mapper::new(&cart88(&vec![0; units * 0x4000], &chr(8))).is_ok(), "{} KiB", units * 16);
    }
    for units in [3usize, 6, 16] {
        let err = Mapper::new(&cart(&vec![0; units * 0x4000], &chr(8))).unwrap_err();
        assert!(err.to_string().contains("mapper 206 PRG-ROM"), "{} KiB: {err}", units * 16);
        let err = Mapper::new(&cart88(&vec![0; units * 0x4000], &chr(8))).unwrap_err();
        assert!(err.to_string().contains("mapper 88 PRG-ROM"), "{} KiB: {err}", units * 16);
    }
    for units in [1usize, 8] {
        assert!(Mapper::new(&cart154(0, &vec![0; units * 0x4000], &chr(8))).is_ok(), "{} KiB", units * 16);
        assert!(Mapper::new(&cart76(&vec![0; units * 0x4000], &chr(8))).is_ok(), "{} KiB", units * 16);
        assert!(Mapper::new(&cart95(0, &vec![0; units * 0x4000], &chr(8))).is_ok(), "{} KiB", units * 16);
    }
    for units in [3usize, 16] {
        let err = Mapper::new(&cart154(0, &vec![0; units * 0x4000], &chr(8))).unwrap_err();
        assert!(err.to_string().contains("mapper 154 PRG-ROM"), "{} KiB: {err}", units * 16);
        let err = Mapper::new(&cart76(&vec![0; units * 0x4000], &chr(8))).unwrap_err();
        assert!(err.to_string().contains("mapper 76 PRG-ROM"), "{} KiB: {err}", units * 16);
        let err = Mapper::new(&cart95(0, &vec![0; units * 0x4000], &chr(8))).unwrap_err();
        assert!(err.to_string().contains("mapper 95 PRG-ROM"), "{} KiB: {err}", units * 16);
    }
    // CHR: up to 64 KiB on mapper 206, 128 KiB on mappers 88, 154 and 76.
    let err = Mapper::new(&cart(&prg(8, &[]), &chr(128))).unwrap_err();
    assert!(err.to_string().contains("mapper 206 CHR"), "128 KiB: {err}");
    assert!(Mapper::new(&cart88(&prg(8, &[]), &chr(128))).is_ok(), "128 KiB");
    let err = Mapper::new(&cart88(&prg(8, &[]), &chr(256))).unwrap_err();
    assert!(err.to_string().contains("mapper 88 CHR"), "256 KiB: {err}");
    assert!(Mapper::new(&cart154(0, &prg(8, &[]), &chr(128))).is_ok(), "128 KiB");
    let err = Mapper::new(&cart154(0, &prg(8, &[]), &chr(256))).unwrap_err();
    assert!(err.to_string().contains("mapper 154 CHR"), "256 KiB: {err}");
    assert!(Mapper::new(&cart76(&prg(8, &[]), &chr(128))).is_ok(), "128 KiB");
    let err = Mapper::new(&cart76(&prg(8, &[]), &chr(256))).unwrap_err();
    assert!(err.to_string().contains("mapper 76 CHR"), "256 KiB: {err}");
    assert!(Mapper::new(&cart95(0, &prg(8, &[]), &chr(64))).is_ok(), "64 KiB");
    let err = Mapper::new(&cart95(0, &prg(8, &[]), &chr(128))).unwrap_err();
    assert!(err.to_string().contains("mapper 95 CHR"), "128 KiB: {err}");
    // Submapper 1 does not unbank mapper 95's PRG either.
    let img = image(95, 1, 0, &prg(8, &[]), &chr(8));
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    set(&mut nes, 6, 5);
    assert_eq!(prg_windows(&nes)[0], 5);
    // Submapper 1 does not unbank mapper 76's PRG.
    let img = image(76, 1, 0, &prg(8, &[]), &chr(8));
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    set(&mut nes, 6, 5);
    assert_eq!(prg_windows(&nes)[0], 5);
    // Submapper 1: at most 32 KiB of PRG-ROM.
    let img = image(206, 1, 0, &prg(8, &[]), &chr(8));
    let err = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("submapper 1"), "64 KiB: {err}");
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = Nes::new(&cart(&prg(8, &[]), &[])).unwrap();
    assert_eq!(nes.bus.mapper.chr_len(), 0x8000);
    for bank in 0..16u8 {
        set(&mut nes, 0, 2 * bank);
        nes.bus.mapper.ppu_write(0x0410, 0x40 | bank);
    }
    for bank in 0..16 {
        assert_eq!(nes.bus.mapper.chr_peek(bank * 0x800 + 0x410), 0x40 | bank as u8);
    }
    set(&mut nes, 4, 0x13);
    nes.bus.mapper.ppu_write(0x1810, 0xA5);
    let state = nes.save_state();
    nes.bus.mapper.ppu_write(0x1810, 0xEE);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.ppu_peek(0x1810), 0xA5, "CHR-RAM and bank restored");
    assert_eq!(nes.bus.mapper.chr_peek(0x13 * 0x400 + 0x10), 0xA5);
}

#[test]
fn save_state_restores_the_registers() {
    let mut nes = Nes::new(&cart88(&prg(16, &[]), &chr(128))).unwrap();
    for (reg, value) in [(0, 9), (1, 0x12), (2, 1), (3, 2), (4, 3), (5, 4), (6, 3), (7, 4)] {
        set(&mut nes, reg, value);
    }
    write(&mut nes, 0x8000, 5);
    let state = nes.save_state();
    for reg in 0..8 {
        set(&mut nes, reg, 0x0C);
    }
    assert_eq!(prg_windows(&nes), [12, 12, 14]);
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [3, 4, 14]);
    assert_eq!(chr_windows(&nes), [8, 9, 0x12, 0x13, 0x41, 0x42, 0x43, 0x44]);
    assert_eq!(nes.bus.read_access(0xA001), 0xEE, "PRG mapping restored");
    write(&mut nes, 0x8001, 0x20);
    assert_eq!(chr_windows(&nes)[7], 0x60, "select register restored");
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 1, 14]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 0x44, 0x45, 0x46, 0x47]);
}

#[test]
fn save_state_restores_the_page_of_mapper_154() {
    let mut nes = Nes::new(&cart154(0x00, &prg(16, &[]), &chr(128))).unwrap();
    set(&mut nes, 0x44, 0x4A);
    set(&mut nes, 0x46, 0x47);
    let state = nes.save_state();
    write(&mut nes, 0xC000, 0x00);
    set(&mut nes, 4, 0x01);
    set(&mut nes, 6, 0x02);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenLow);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh, "page restored");
    assert_eq!(chr_windows(&nes)[6], 0x4A);
    assert_eq!(prg_windows(&nes), [7, 1, 14]);
    // A mapper 88 state does not load into mapper 154's board, nor the reverse.
    let other = Nes::new(&cart88(&prg(16, &[]), &chr(128))).unwrap().save_state();
    assert!(nes.load_state(&other).is_err());
    let mut other = Nes::new(&cart88(&prg(16, &[]), &chr(128))).unwrap();
    assert!(other.load_state(&state).is_err());
    nes.power_on();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenLow, "power-on page");
}

/// A program at $E000 that, for each bank X below `banks - 2`, selects X at $8000 and X + 1
/// at $A000, stores the markers of $8000 and $A000 at $0320+X and $0340+X, calls the routine
/// of each (which counts at $0300+bank) and stores the CHR marker of PPU $1C00 after
/// selecting 1 KiB CHR bank X there, read through $2007, at $0360+X. It ends looping at the
/// address it returns.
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
    a.extend([0xA9, 0x06, 0x8D, 0x00, 0x80, 0x8E, 0x01, 0x80]); // R6 = X
    a.extend([0xA9, 0x07, 0x8D, 0x00, 0x80, 0xE8, 0x8E, 0x01, 0x80, 0xCA]); // R7 = X + 1
    a.extend([0xAD, 0x00, 0x80, 0x9D, 0x20, 0x03]); // LDA $8000 STA $0320,X
    a.extend([0xAD, 0x00, 0xA0, 0x9D, 0x40, 0x03]); // LDA $A000 STA $0340,X
    a.extend([0x20, 0x01, 0x80, 0x20, 0x01, 0xA0]); // JSR $8001 JSR $A001
    a.extend([0xA9, 0x05, 0x8D, 0x00, 0x80, 0x8E, 0x01, 0x80]); // R5 = X
    a.extend([0xA9, 0x1C, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20]); // PPU address $1C00
    a.extend([0xAD, 0x07, 0x20, 0xAD, 0x07, 0x20, 0x9D, 0x60, 0x03]); // LDA $2007 x2 STA $0360,X
    a.extend([0xE8, 0xE0, banks as u8 - 2]); // INX CPX #banks-2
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
    let mut nes = Nes::new(&cart(&prg, &chr(32))).unwrap();
    for _ in 0..100_000 {
        if nes.cpu.pc == end {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, end, "program did not finish");
    for b in 0..BANKS as u16 - 2 {
        assert_eq!(nes.bus.peek(0x0320 + b), b as u8, "PRG bank marker {b} at $8000");
        assert_eq!(nes.bus.peek(0x0340 + b), b as u8 + 1, "PRG bank marker {} at $A000", b + 1);
        assert_eq!(nes.bus.peek(0x0360 + b), b as u8, "CHR bank {b}");
    }
    // Each bank's routine ran once from $8000 and once from $A000, but the first's and the
    // last's only once.
    let counts: Vec<u8> = (0..BANKS as u16).map(|b| nes.bus.peek(0x0300 + b)).collect();
    let mut expected = vec![2; BANKS];
    (expected[0], expected[BANKS - 2], expected[BANKS - 1]) = (1, 1, 0);
    assert_eq!(counts, expected);
}

// ---------------------------------------------------------------------- rendering

const RED: u8 = 0x16;
const GREEN: u8 = 0x2A;

/// A program that fills CIRAM page 0 with tile $00 in palette 0 (red) and page 1 with tile
/// $FF in palette 3 (green), through $2000 and $2400 after selecting the page that mapper 95
/// shows there (bit 5 of R0) and then the one that mapper 154 shows (a write to $C000, which
/// reaches nothing on the other boards), scrolls by half a screen so that the left half shows
/// nametable $2000 and the right half $2400 (vertical mirroring; one page at a time on mappers
/// 154 and 95), turns the background on (from the
/// pattern table that `ctrl`, written to $2000, selects) and sprites off, and then writes
/// $8000 and $8001 in turn from a table in a loop of varying length, so that the select and
/// the bank writes land anywhere in the lines. Every register goes round; PRG switches of R6
/// change the routine it calls (which counts at $0300+bank).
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
    for (page, nametable, fill) in [(0x40u8, 0x24u8, 0xFFu8), (0x00, 0x20, 0x00)] {
        a.extend([0xA9, 0x00, 0x8D, 0x00, 0x80, 0xA9, page >> 1, 0x8D, 0x01, 0x80]); // R0 = page >> 1
        a.extend([0xA9, page, 0x8D, 0x00, 0xC0]); // LDA #page STA $C000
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
    // INX TXA AND #$3F TAY: the next entry of the tables at $FD00 (values) and $FD40 (high
    // bytes of $8000 or $8001; the low byte is the entry's parity), written with STA ($00),Y.
    a.extend([0xE8, 0x8A, 0x29, 0x3F, 0xA8]);
    a.extend([0x29, 0x01, 0x85, 0x00, 0xB9, 0x40, 0xFD, 0x85, 0x01]); // AND #1 STA $00, high byte
    a.extend([0xB9, 0x00, 0xFD, 0xA0, 0x00, 0x91, 0x00]); // LDA $FD00,Y LDY #0 STA ($00),Y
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
    // 32 pairs of a select write and a bank write; R6 selects PRG banks 0-3 in turn.
    for k in 0..32u8 {
        let reg = k % 8;
        let value = match reg {
            6 => k >> 3,
            7 => 4 + (k >> 3),
            _ => k.wrapping_mul(7) ^ k >> 2,
        };
        let i = usize::from(2 * k);
        (fixed[0x1D00 + i], fixed[0x1D00 + i + 1]) = (reg, value);
        (fixed[0x1D40 + i], fixed[0x1D40 + i + 1]) = (0x80, 0x80);
    }
    prg
}

/// Run `cart` with the batched PPU, dot by dot, and caught up at every dot; the pictures and
/// the states must match. Returns the batched console.
fn render_like_dot_by_dot(cart: &Cartridge, what: &str) -> Nes {
    let mut fast = Nes::new(cart).unwrap();
    let mut dots = Nes::new(cart).unwrap();
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switches the CHR banks without catching the PPU up
    // first would show here.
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

/// On mapper 154, the bank writes with bit 6 set (the select writes and the PRG banks have it
/// clear) switch the page mid-frame too, and on mapper 95 the writes to R0 with bit 5 set: the
/// screen shows one page at a time, so both colors show only if they do.
#[test]
fn mid_frame_switches_render_like_dot_by_dot() {
    for (mapper, chr_banks) in [(206, 64), (88, 128), (154, 128), (76, 128), (95, 32)] {
        // Background from $0000 (the 2 KiB banks; R2 and R3 on mapper 76), then from $1000
        // (the 1 KiB banks, from the second 64 KiB on mappers 88 and 154; R4 and R5 on 76).
        for ctrl in [0x00, 0x10] {
            let what = format!("mapper {mapper}, $2000 = {ctrl:#04x}");
            let img = image(mapper, 0, 0x01, &render_program(ctrl), &chr(chr_banks));
            let nes = render_like_dot_by_dot(&Cartridge::from_bytes(&img).unwrap(), &what);
            for b in 0..4 {
                assert!(nes.bus.peek(0x0300 + b) != 0, "{what}: the loop ran in bank {b}");
            }
            let colors = |c: u8| nes.frame_buffer().iter().filter(|&&p| p as u8 & 0x3F == c).count();
            assert!(colors(RED) > 1000 && colors(GREEN) > 1000, "{what}: both nametables show");
        }
    }
}
