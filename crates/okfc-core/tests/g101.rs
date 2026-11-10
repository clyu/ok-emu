//! Mapper 32 (Irem G-101): the register decoding, PRG banking and its two modes, CHR banking,
//! the mirroring, Major League's board (submapper 1) with its fixed one screen and no $9000,
//! PRG-RAM, header checks, register writes while the PPU renders, in batches like dot by dot,
//! and save states, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::g101::{G101, G101State};
use okfc_core::mapper::{Mapper, MapperError, MapperSnapshot, Nametable};

/// 8 KiB PRG-ROM banks of the test board (256 KiB, as many as the five bank bits reach, like
/// Ai Sensei no Oshiete).
const PRG_BANKS: usize = 32;
/// 1 KiB CHR-ROM banks (256 KiB, as many as the registers reach).
const CHR_BANKS: usize = 256;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    /// NES 2.0 submapper: 1 is Major League's board.
    submapper: u8,
    /// PRG-RAM in bytes (battery-backed if `battery`).
    prg_ram: usize,
    battery: bool,
    /// Vertical mirroring at power-on (else horizontal).
    vertical: bool,
    /// 8 KiB of CHR-RAM instead of CHR-ROM.
    chr_ram: bool,
}

/// Like Ai Sensei no Oshiete: no PRG-RAM, CHR-ROM, a horizontal header.
const PLAIN: Header = Header { submapper: 0, prg_ram: 0, battery: false, vertical: false, chr_ram: false };
/// Like Image Fight: 8 KiB of PRG-RAM.
const RAM: Header = Header { prg_ram: 0x2000, ..PLAIN };
/// Major League's board.
const MAJOR_LEAGUE: Header = Header { submapper: 1, ..PLAIN };

/// NES 2.0 mapper 32 image: 8 KiB PRG banks starting with their bank number, 1 KiB CHR banks
/// with their number in the first byte and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { CHR_BANKS / 8 };
    let shift = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let (ram, nvram) = if h.battery { (0, shift(h.prg_ram)) } else { (shift(h.prg_ram), 0) };
    let flags6 = u8::from(h.battery) << 1 | u8::from(h.vertical);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom as u8, flags6, 0x28];
    img.extend_from_slice(&[h.submapper << 4, 0, nvram << 4 | ram, if h.chr_ram { 0x07 } else { 0 }, 0, 0, 0, 0]);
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

fn cart(h: Header, prg: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(h, prg)).unwrap()
}

fn console(h: Header) -> Nes {
    Nes::new(&cart(h, &idle_prg(PRG_BANKS))).unwrap()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &G101 {
    match &nes.bus.mapper {
        Mapper::G101(m) => m,
        _ => panic!("not a G-101 board"),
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

/// The CIRAM page each of the four nametables shows.
fn nametables(nes: &Nes) -> [Nametable; 4] {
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
    let mut nes = console(PLAIN);
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (32, "Irem G-101"));
    assert_eq!(prg_windows(&nes), [0, 1, 30, 31]);
    let small = cart(PLAIN, &idle_prg(16));
    assert_eq!(prg_windows(&Nes::new(&small).unwrap()), [0, 1, 14, 15], "128 KiB, like Image Fight");
    // So does the power button.
    write(&mut nes, 0x8000, 9);
    write(&mut nes, 0xA000, 10);
    write(&mut nes, 0x9000, 0x02);
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 1, 30, 31]);
    assert_eq!(board(&nes).state().control, 0x01, "the header's horizontal mirroring");
}

#[test]
fn prg_registers_switch_8000_and_a000() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x8000, 0x05);
    write(&mut nes, 0xA000, 0x1A);
    assert_eq!(prg_windows(&nes), [0x05, 0x1A, 30, 31]);
    // Each register covers its 4 KiB, as Image Fight's writes to $8FFF and $AFFF need, and
    // only the five bits that reach PRG-ROM A13-A17 count.
    write(&mut nes, 0x8FFF, 0xE7);
    write(&mut nes, 0xA123, 0x3E);
    assert_eq!(prg_windows(&nes), [0x07, 0x1E, 30, 31]);
    assert_eq!(board(&nes).state().prg_banks, [0x07, 0x1E]);
    // Smaller images wrap the bank numbers at their size.
    let mut small = Nes::new(&cart(PLAIN, &idle_prg(16))).unwrap();
    write(&mut small, 0x8000, 0x13);
    write(&mut small, 0xA000, 0x1F);
    assert_eq!(prg_windows(&small), [3, 15, 14, 15]);
    // Nothing is decoded at $C000-$FFFF.
    for addr in [0xC000, 0xCFFF, 0xD000, 0xE000, 0xF000, 0xFFFF] {
        write(&mut nes, addr, 0x11);
    }
    assert_eq!(prg_windows(&nes), [0x07, 0x1E, 30, 31]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(board(&nes).state().control, 0x01);
}

#[test]
fn prg_mode_swaps_8000_and_c000() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x8000, 5);
    write(&mut nes, 0xA000, 6);
    // Bit 1: register $8000 switches $C000, and $8000 shows the second-to-last bank. Ai Sensei
    // no Oshiete writes 3 at reset.
    write(&mut nes, 0x9000, 0x03);
    assert_eq!(prg_windows(&nes), [30, 6, 5, 31]);
    write(&mut nes, 0x8000, 9);
    assert_eq!(prg_windows(&nes), [30, 6, 9, 31]);
    // Bits 2-7 do nothing, and the register covers $9000-$9FFF.
    write(&mut nes, 0x9FFF, 0xFD);
    assert_eq!(prg_windows(&nes), [9, 6, 30, 31]);
    assert_eq!(board(&nes).state().control, 0x01);
    write(&mut nes, 0x9ABC, 0x02);
    assert_eq!(prg_windows(&nes), [30, 6, 9, 31]);
    // Smaller images fix their own second-to-last bank.
    let mut nes = Nes::new(&cart(PLAIN, &idle_prg(16))).unwrap();
    write(&mut nes, 0x9000, 0x02);
    assert_eq!(prg_windows(&nes), [14, 1, 0, 15]);
}

#[test]
fn chr_banks_take_eight_bits() {
    let mut nes = console(PLAIN);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on");
    let banks = [0x00, 0xFF, 0x80, 0x7F, 0x11, 0xA5, 0x5A, 0xC3];
    for (w, &b) in banks.iter().enumerate() {
        write(&mut nes, 0xB000 + w as u16, b);
    }
    assert_eq!(chr_windows(&nes), banks);
    assert_eq!(board(&nes).state().chr_banks, banks);
    // A2-A0 select the register, and A11-A3 are not decoded: Image Fight writes $BFF0-$BFF7.
    write(&mut nes, 0xBFF0, 0x21);
    write(&mut nes, 0xB00F, 0x22);
    assert_eq!(chr_windows(&nes), [0x21, 0xFF, 0x80, 0x7F, 0x11, 0xA5, 0x5A, 0x22]);
    assert_eq!(prg_windows(&nes), [0, 1, 30, 31]);
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = console(Header { chr_ram: true, ..PLAIN });
    for w in 0..8u16 {
        write(&mut nes, 0xB000 + w, 7 - w as u8);
    }
    // 8 KiB: the bank numbers wrap at 8.
    write(&mut nes, 0xB007, 0xF8);
    for w in 0..8u16 {
        nes.bus.mapper.ppu_write(w * 0x400 + 1, 0xA0 + w as u8);
    }
    let page = |n: usize| nes.bus.mapper.chr_peek(n * 0x400 + 1);
    assert_eq!([page(7), page(6), page(1), page(0)], [0xA0, 0xA1, 0xA6, 0xA7]);
}

#[test]
fn mirroring() {
    let mut nes = console(PLAIN);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "the header's at power-on");
    let vertical = console(Header { vertical: true, ..PLAIN });
    assert_eq!(vertical.bus.mapper.mirroring(), Mirroring::Vertical, "the header's at power-on");
    // Bit 0: 0 vertical, 1 horizontal; the others do nothing to it.
    for (v, m) in [(0x00, Mirroring::Vertical), (0x01, Mirroring::Horizontal), (0xFE, Mirroring::Vertical)] {
        write(&mut nes, 0x9000, v);
        assert_eq!(nes.bus.mapper.mirroring(), m, "{v:02X}");
    }
    // $9FFF is $9000 too, as Image Fight's reset code needs.
    write(&mut nes, 0x9FFF, 0x01);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    // Writes to $2000 land in CIRAM where the mirroring says.
    write(&mut nes, 0x9000, 0x00);
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2805), 0x77, "vertical");
    write(&mut nes, 0x9000, 0x01);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2405), 0x77, "horizontal");
    assert!(nes.bus.mapper.write_reaches_ppu(0x9000, 0) && nes.bus.mapper.write_reaches_ppu(0x9FFF, 0));
    assert!(nes.bus.mapper.write_reaches_ppu(0xB000, 0) && nes.bus.mapper.write_reaches_ppu(0xBFFF, 0));
    assert!(!nes.bus.mapper.write_reaches_ppu(0x8000, 0) && !nes.bus.mapper.write_reaches_ppu(0xA000, 0));
}

#[test]
fn major_league_has_one_screen_and_no_9000() {
    // The header's mirroring does not matter: CIRAM A10 is tied high, which puts every
    // nametable on CIRAM page 1.
    for vertical in [false, true] {
        let nes = console(Header { vertical, ..MAJOR_LEAGUE });
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh);
        assert_eq!(nametables(&nes), [Nametable::Ciram(1); 4]);
        assert!(board(&nes).is_one_screen());
    }
    let mut nes = console(MAJOR_LEAGUE);
    write(&mut nes, 0x8000, 5);
    write(&mut nes, 0xA000, 6);
    // $9000 sets neither the mirroring nor the PRG mode.
    for v in [0x00, 0x01, 0x02, 0x03, 0xFF] {
        write(&mut nes, 0x9000, v);
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh, "{v:02X}");
        assert_eq!(prg_windows(&nes), [5, 6, 30, 31], "{v:02X}");
    }
    assert_eq!(board(&nes).state().control, 0);
    assert!(!nes.bus.mapper.write_reaches_ppu(0x9000, 3), "nothing for the PPU to see");
    // The rest of the chip works as on the other boards.
    write(&mut nes, 0x8000, 7);
    write(&mut nes, 0xB003, 0x44);
    assert_eq!(prg_windows(&nes), [7, 6, 30, 31]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 0x44, 4, 5, 6, 7]);
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2C10, 0x5A);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2010), 0x5A);
}

#[test]
fn unsupported_headers_are_rejected() {
    let make = |prg: &[u8], h: Header| Nes::new(&cart(h, prg));
    // A power of two from 16 to 256 KiB of PRG-ROM.
    assert!(make(&idle_prg(64), PLAIN).is_err());
    assert!(make(&idle_prg(6), PLAIN).is_err());
    assert!(make(&idle_prg(2), PLAIN).is_ok());
    // At most 8 KiB of PRG-RAM.
    assert!(make(&idle_prg(16), Header { prg_ram: 0x8000, ..PLAIN }).is_err());
    assert!(make(&idle_prg(16), RAM).is_ok());
    // Submappers 0 and 1 only.
    for submapper in 2..16 {
        let err = make(&idle_prg(16), Header { submapper, ..PLAIN }).unwrap_err();
        assert!(err.to_string().contains("mapper 32 submapper"), "{submapper}: {err}");
    }
}

// ---------------------------------------------------------------------- $6000-$7FFF

#[test]
fn prg_ram_is_always_enabled() {
    for h in [RAM, Header { battery: true, ..RAM }] {
        let mut nes = console(h);
        write(&mut nes, 0x6000, 0x5A);
        write(&mut nes, 0x7FFF, 0xA5);
        for addr in [0x8000, 0x9000, 0xA000, 0xB000] {
            write(&mut nes, addr, 0);
        }
        assert_eq!([nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)], [0x5A, 0xA5], "{h:?}");
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0x2000);
        if h.battery {
            assert_eq!(nes.battery_ram()[0x1FFF], 0xA5);
        }
    }
}

#[test]
fn missing_ram_is_open_bus() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x6000, 0x3C);
    write(&mut nes, 0x7000, 0x3C);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x61), 0x61);
    assert_eq!(prg_windows(&nes), [0, 1, 30, 31], "the write reached no register");
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "the write reached no register");
}

// ---------------------------------------------------------------------- save states

#[test]
fn save_state_restores_the_registers() {
    let mut nes = console(PLAIN);
    for (addr, value) in [(0x8000, 5), (0xA000, 6), (0x9000, 0x02), (0xB003, 0x33)] {
        write(&mut nes, addr, value);
    }
    let state = nes.save_state();
    for (addr, value) in [(0x8000, 1), (0xA000, 2), (0x9000, 0x01), (0xB003, 0)] {
        write(&mut nes, addr, value);
    }
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [30, 6, 5, 31]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 0x33, 4, 5, 6, 7]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
}

#[test]
fn restore_refuses_states_the_board_cannot_reach() {
    let mut nes = console(MAJOR_LEAGUE);
    let state = |prg_banks, control| MapperSnapshot::G101 {
        state: G101State { prg_banks, control, chr_banks: [0; 8] },
        chr_ram: None,
    };
    assert!(nes.bus.mapper.restore(&state([3, 4], 0)).is_ok());
    // Major League's board keeps no $9000; a bank wider than five bits does not exist either.
    for bad in [state([3, 4], 0x02), state([3, 4], 0x01), state([0x20, 4], 0)] {
        assert!(matches!(nes.bus.mapper.restore(&bad), Err(MapperError::StateMismatch)), "{bad:?}");
    }
    let mut nes = console(PLAIN);
    assert!(nes.bus.mapper.restore(&state([3, 4], 0x03)).is_ok());
    assert!(matches!(nes.bus.mapper.restore(&state([3, 4], 0x04)), Err(MapperError::StateMismatch)));
}

// ---------------------------------------------------------------------- rendering

fn poke(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
}

/// A program that keeps rewriting the CHR banks, the mirroring and the PRG mode, the PRG
/// banks, the pattern tables and the sprite size through $2000, with background and sprites
/// on, so that the writes land anywhere in the lines. It scrolls too, so that the mirroring
/// shows.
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
        0x8D, 0xF0, 0xBF, 0x49, 0x05, // STA $BFF0 EOR #$05
        0x8D, 0x05, 0xB0, 0x49, 0x0B, // STA $B005 EOR #$0B
        0x8D, 0x03, 0xB0, 0x49, 0x16, // STA $B003 EOR #$16
        0x8D, 0x06, 0xB0, 0x4A, // STA $B006 LSR A
        0x8D, 0xFF, 0x9F, 0x8A, // STA $9FFF TXA      ; mirroring and PRG mode
        0x8D, 0x00, 0x80, 0x0A, // STA $8000 ASL A
        0x8D, 0x00, 0xA0, // STA $A000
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
    for h in [PLAIN, MAJOR_LEAGUE] {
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
        assert!(board(&fast).state().chr_banks != [0, 1, 2, 3, 4, 5, 6, 7], "{h:?}: the loop ran");
    }
}
