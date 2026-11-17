//! Mapper 75 (Konami VRC1): PRG and CHR banking, mirroring, PRG-RAM, header checks, save
//! states, and register writes while the PPU renders, in batches like dot by dot, using
//! synthetic cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::vrc1::Vrc1State;
use okfc_core::mapper::{Mapper, Vrc1};

/// `JMP $E010`: a CPU that leaves the board alone.
const IDLE: [u8; 3] = [0x4C, 0x10, 0xE0];

/// NES 2.0 image of mapper 75. `flags6` gives the mirroring bits and the battery; `prg_ram`
/// is header byte 10 (the PRG-RAM and PRG-NVRAM shifts). Without `chr`, the board has 8 KiB
/// of CHR-RAM.
fn image(prg: &[u8], chr: &[u8], flags6: u8, prg_ram: u8) -> Vec<u8> {
    let chr_ram = if chr.is_empty() { 0x07 } else { 0 };
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, 0xB0 | flags6, 0x48, 0, 0, prg_ram, chr_ram];
    img.extend_from_slice(&[0; 4]);
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

fn cart(prg: &[u8], chr: &[u8], flags6: u8, prg_ram: u8) -> Cartridge {
    Cartridge::from_bytes(&image(prg, chr, flags6, prg_ram)).unwrap()
}

/// `len` bytes of PRG-ROM in which each 8 KiB bank starts with its number. The last bank holds
/// `code` at $E010 and the vectors: reset to $E010, NMI and IRQ to an RTI at $E00F.
fn prg(len: usize, code: &[u8]) -> Vec<u8> {
    let mut prg = vec![0xEA; len];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        bank[0] = b as u8;
    }
    let last = len - 0x2000;
    prg[last + 0x0F] = 0x40;
    prg[last + 0x10..][..code.len()].copy_from_slice(code);
    prg[last + 0x1FFA..].copy_from_slice(&[0x0F, 0xE0, 0x10, 0xE0, 0x0F, 0xE0]);
    prg
}

/// `banks` 4 KiB CHR banks whose every byte is the bank's number.
fn chr_numbered(banks: usize) -> Vec<u8> {
    (0..banks * 0x1000).map(|i| (i / 0x1000) as u8).collect()
}

/// `banks` 4 KiB CHR banks with a pattern of their own.
fn chr_patterned(banks: usize) -> Vec<u8> {
    (0..banks * 0x1000).map(|i| (i as u32).wrapping_mul(37) as u8 ^ ((i >> 12) as u8).wrapping_mul(11)).collect()
}

fn console(chr: &[u8]) -> Nes {
    Nes::new(&cart(&prg(0x20000, &IDLE), chr, 0, 0)).unwrap()
}

fn board(nes: &Nes) -> &Vrc1 {
    match &nes.bus.mapper {
        Mapper::Vrc1(m) => m,
        _ => panic!("not a VRC1 board"),
    }
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

/// Bank markers at $8000, $A000, $C000 and $E000.
fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
}

/// Banks of [`chr_numbered`] shown at PPU $0000 and $1000.
fn chr_halves(nes: &Nes) -> [u8; 2] {
    [0x0000, 0x1000].map(|a| nes.bus.mapper.ppu_peek(a))
}

#[test]
fn three_8_kib_prg_banks_and_the_last() {
    let mut nes = console(&chr_numbered(32));
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (75, "Konami VRC1"));
    assert_eq!(prg_windows(&nes), [0, 0, 0, 15], "power-on: bank 0, and the last at $E000");
    write(&mut nes, 0x8000, 5);
    write(&mut nes, 0xA000, 6);
    write(&mut nes, 0xC000, 7);
    assert_eq!(prg_windows(&nes), [5, 6, 7, 15]);
    // A12-A15 decode the registers, and they keep bits 0-3.
    write(&mut nes, 0x8FFF, 0xF9);
    write(&mut nes, 0xAABC, 0x1A);
    write(&mut nes, 0xC123, 0x2B);
    assert_eq!(prg_windows(&nes), [9, 10, 11, 15]);
    for addr in [0x9000, 0xB000, 0xD000, 0xE000, 0xF000, 0x6000] {
        write(&mut nes, addr, 3);
    }
    assert_eq!(prg_windows(&nes), [9, 10, 11, 15], "other registers leave PRG alone");
    assert_eq!(board(&nes).state().prg_banks, [9, 10, 11]);

    // 64 KiB: the bank numbers wrap, and the last bank moves down.
    let mut small = Nes::new(&cart(&prg(0x10000, &IDLE), &chr_numbered(32), 0, 0)).unwrap();
    write(&mut small, 0x8000, 0x0E);
    write(&mut small, 0xA000, 0x09);
    write(&mut small, 0xC000, 0x07);
    assert_eq!(prg_windows(&small), [6, 1, 7, 7]);
}

#[test]
fn two_4_kib_chr_banks_with_high_bits_from_9000() {
    let mut nes = console(&chr_numbered(32));
    assert_eq!(chr_halves(&nes), [0, 0]);
    write(&mut nes, 0xE000, 3);
    write(&mut nes, 0xF000, 4);
    assert_eq!(chr_halves(&nes), [3, 4]);
    write(&mut nes, 0xEFFF, 0xFC);
    write(&mut nes, 0xF555, 0x2D);
    assert_eq!(chr_halves(&nes), [12, 13], "bits 0-3");
    write(&mut nes, 0x9000, 0x02);
    assert_eq!(chr_halves(&nes), [28, 13], "$9000 bit 1: bit 4 of the bank at $0000");
    write(&mut nes, 0x9ABC, 0x04);
    assert_eq!(chr_halves(&nes), [12, 29], "$9000 bit 2: bit 4 of the bank at $1000");
    write(&mut nes, 0x9000, 0xFF);
    assert_eq!(chr_halves(&nes), [28, 29]);
    assert_eq!(board(&nes).state(), &Vrc1State { prg_banks: [0; 3], misc: 0x07, chr_low: [12, 13] });
    let banks = (0..2).map(|half| board(&nes).chr_bank(half)).collect::<Vec<_>>();
    assert_eq!(banks, [28, 29]);

    // 64 KiB: the bank numbers wrap.
    let mut small = console(&chr_numbered(16));
    write(&mut small, 0x9000, 0x06);
    write(&mut small, 0xE000, 0x05);
    write(&mut small, 0xF000, 0x0B);
    assert_eq!(chr_halves(&small), [5, 11]);
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = console(&[]);
    assert_eq!(nes.bus.mapper.chr_len(), 0x2000);
    write(&mut nes, 0xE000, 1);
    write(&mut nes, 0xF000, 0);
    nes.bus.mapper.ppu_write(0x0010, 0x41);
    nes.bus.mapper.ppu_write(0x1010, 0x40);
    assert_eq!((nes.bus.mapper.chr_peek(0x0010), nes.bus.mapper.chr_peek(0x1010)), (0x40, 0x41));
    let state = nes.save_state();
    nes.bus.mapper.ppu_write(0x0010, 0xEE);
    write(&mut nes, 0xE000, 0);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.ppu_peek(0x0010), 0x41, "CHR-RAM and banks restored");
}

#[test]
fn bit_0_of_9000_selects_the_mirroring() {
    let mut nes = console(&chr_numbered(32));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    for (addr, value, want) in [
        (0x9000, 1, Mirroring::Horizontal),
        (0x9FFF, 0xFE, Mirroring::Vertical),
        (0x9123, 7, Mirroring::Horizontal),
        (0x8000, 0, Mirroring::Horizontal),
        (0xB000, 0, Mirroring::Horizontal),
    ] {
        write(&mut nes, addr, value);
        assert_eq!(nes.bus.mapper.mirroring(), want, "${addr:04X} = {value}");
    }

    // Four nametables (Vs. System boards): the bit does nothing.
    let mut four = Nes::new(&cart(&prg(0x20000, &IDLE), &chr_numbered(32), 0x08, 0)).unwrap();
    for value in [0, 1] {
        write(&mut four, 0x9000, value);
        assert_eq!(four.bus.mapper.mirroring(), Mirroring::FourScreen);
    }
}

#[test]
fn prg_ram_only_if_the_header_gives_some() {
    let mut nes = console(&chr_numbered(32));
    write(&mut nes, 0x6000, 0x12);
    nes.bus.open_bus = 0x5D;
    assert_eq!(nes.bus.read_access(0x6000), 0x5D, "open bus");
    assert!(nes.battery_ram().is_empty());

    let mut ram = Nes::new(&cart(&prg(0x20000, &IDLE), &chr_numbered(32), 0x02, 0x70)).unwrap();
    write(&mut ram, 0x6000, 0x12);
    write(&mut ram, 0x7FFF, 0x34);
    write(&mut ram, 0x8000, 3);
    assert_eq!((ram.bus.read_access(0x6000), ram.bus.read_access(0x7FFF)), (0x12, 0x34));
    let battery = ram.battery_ram();
    assert_eq!((battery.len(), battery[0], battery[0x1FFF]), (0x2000, 0x12, 0x34));
}

#[test]
fn unsupported_headers_are_rejected() {
    let chr = chr_numbered(32);
    for len in [0x4000, 0x8000, 0x20000] {
        assert!(Mapper::new(&cart(&prg(len, &[]), &chr, 0, 0)).is_ok(), "{} KiB", len / 1024);
    }
    for len in [0x40000, 0x18000] {
        let err = Mapper::new(&cart(&prg(len, &[]), &chr, 0, 0)).unwrap_err();
        assert!(err.to_string().contains("VRC1 PRG-ROM"), "{} KiB: {err}", len / 1024);
    }
    let err = Mapper::new(&cart(&prg(0x20000, &[]), &chr_numbered(64), 0, 0)).unwrap_err();
    assert!(err.to_string().contains("VRC1 CHR"), "256 KiB: {err}");
}

#[test]
fn save_state_restores_the_registers() {
    let mut nes = console(&chr_numbered(32));
    for (addr, value) in [(0x8000, 5), (0xA000, 6), (0xC000, 7), (0x9000, 3), (0xE000, 8), (0xF000, 9)] {
        write(&mut nes, addr, value);
    }
    let state = nes.save_state();
    let want = Vrc1State { prg_banks: [5, 6, 7], misc: 3, chr_low: [8, 9] };
    assert_eq!(board(&nes).state(), &want);
    for (addr, value) in [(0x8000, 1), (0xA000, 2), (0xC000, 3), (0x9000, 4), (0xE000, 0), (0xF000, 1)] {
        write(&mut nes, addr, value);
    }
    nes.load_state(&state).unwrap();
    assert_eq!(board(&nes).state(), &want);
    assert_eq!((prg_windows(&nes), chr_halves(&nes)), ([5, 6, 7, 15], [24, 9]));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    nes.power_on();
    assert_eq!((prg_windows(&nes), chr_halves(&nes)), ([0, 0, 0, 15], [0, 0]));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
}

// ---------------------------------------------------------------------- rendering

fn poke(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
}

/// A program that keeps rewriting every register, the pattern tables and the sprite size
/// through $2000, with background and sprites on, so that the writes land anywhere in the
/// lines. It scrolls too, so that the mirroring shows.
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
        0x8D, 0x00, 0xE0, 0x49, 0x05, // STA $E000 EOR #$05
        0x8D, 0x00, 0xF0, 0x49, 0x0B, // STA $F000 EOR #$0B
        0x8D, 0x00, 0x90, 0x49, 0x16, // STA $9000 EOR #$16
        0x8D, 0x00, 0x80, 0x8A, // STA $8000 TXA
        0x8D, 0x00, 0xA0, 0x4A, // STA $A000 LSR A
        0x8D, 0x00, 0xC0, 0x8A, // STA $C000 TXA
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
    for flags6 in [0x00, 0x08] {
        let cart = cart(&prg(0x20000, &busy_program()), &chr_patterned(32), flags6, 0);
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
            assert!(fast.frame_buffer() == dots.frame_buffer(), "flags6 {flags6:02X}, frame {frame}: pixels (dots)");
            assert!(
                fast.frame_buffer() == lockstep.frame_buffer(),
                "flags6 {flags6:02X}, frame {frame}: pixels (lockstep)"
            );
            assert!(fast.save_state() == dots.save_state(), "flags6 {flags6:02X}, frame {frame}: state differs");
        }
        assert!(board(&fast).state().chr_low != [0, 0], "flags6 {flags6:02X}: the loop ran");
    }
}
