//! Programs on a console with a DSP-1 board: the S-CPU hands the µPD77C25 numbers through DR,
//! waiting on SR's RQM, and reads back what its firmware works out.

mod common;

use common::NATIVE;
use oksfc_core::cart::{Cartridge, DspChip};
use oksfc_core::upd77c25::Firmware;
use oksfc_core::upd77c25::asm::{alu, brch, dst, jp, ld, mov, op, p, src};
use oksfc_core::{Snes, SnesError};

/// Pairs of numbers that the S-CPU multiplies, from $00:A000 and $00:A100.
const PAIRS: usize = 32;

/// The firmware: it takes K and L through DR, a word each, and hands back the high and the
/// low word of K × L × 2, for ever.
fn firmware() -> Firmware {
    Firmware::new(
        &[
            mov(src::DR, dst::NON),
            jp(brch::JRQM, 1),
            mov(src::DR, dst::K),
            jp(brch::JRQM, 3),
            // The last word leaves RQM clear until the result is there.
            mov(src::DRNF, dst::L),
            ld(0, dst::A),
            op(alu::OR, p::M, false, src::TRB, dst::NON),
            mov(src::A, dst::DR),
            jp(brch::JRQM, 8),
            ld(0, dst::A),
            op(alu::OR, p::N, false, src::TRB, dst::NON),
            mov(src::A, dst::DR),
            jp(brch::JRQM, 12),
            jp(brch::JMP, 0),
        ],
        &[],
    )
}

/// The numbers multiplied: K, L.
fn pair(i: usize) -> (u16, u16) {
    match i {
        0 => (0x8000, 0x8000),
        1 => (0xFFFF, 0x0001),
        _ => ((i as u16).wrapping_mul(0x1D37) ^ 0x5A5A, 0x8123u16.wrapping_add((i as u16).wrapping_mul(0x0731))),
    }
}

/// The words that the firmware hands back for pair `i`: M, N.
fn product(i: usize) -> (u16, u16) {
    let (k, l) = pair(i);
    let p = ((i32::from(k as i16) * i32::from(l as i16)) as u32) << 1;
    ((p >> 16) as u16, p as u16)
}

/// A LoROM DSP-1 board of 128 KiB without SRAM (DR at $30:8000, SR at $30:C000), with the
/// firmware: the S-CPU multiplies the pairs, keeping M at $0100 and N at $0200 a word each,
/// over and over, counting the rounds in $0300.
fn cart() -> Cartridge {
    // Wait for RQM, at $8800.
    let wait: &[u8] = &[
        0xAF, 0x00, 0xC0, 0x30, // LDA $30:C000
        0x10, 0xFA, // BPL wait
        0x60, // RTS
    ];
    let body: &[u8] = &[
        0x20,
        0x00,
        0x88, // JSR wait
        0xC2,
        0x20, // REP #$20
        0xBD,
        0x00,
        0xA0, // LDA $A000,X
        0x8F,
        0x00,
        0x80,
        0x30, // STA $30:8000
        0xE2,
        0x20, // SEP #$20
        0x20,
        0x00,
        0x88, // JSR wait
        0xC2,
        0x20, // REP #$20
        0xBD,
        0x00,
        0xA1, // LDA $A100,X
        0x8F,
        0x00,
        0x80,
        0x30, // STA $30:8000
        0xE2,
        0x20, // SEP #$20
        0x20,
        0x00,
        0x88, // JSR wait
        0xC2,
        0x20, // REP #$20
        0xAF,
        0x00,
        0x80,
        0x30, // LDA $30:8000
        0x9D,
        0x00,
        0x01, // STA $0100,X
        0xE2,
        0x20, // SEP #$20
        0x20,
        0x00,
        0x88, // JSR wait
        0xC2,
        0x20, // REP #$20
        0xAF,
        0x00,
        0x80,
        0x30, // LDA $30:8000
        0x9D,
        0x00,
        0x02, // STA $0200,X
        0xE2,
        0x20, // SEP #$20
        0xE8,
        0xE8, // INX; INX
        0xE0,
        (PAIRS * 2) as u8,
        0x00, // CPX #PAIRS*2
    ];
    let mut code = [NATIVE, &[0xA2, 0x00, 0x00], body].concat();
    code.extend_from_slice(&[0xD0, (-(body.len() as i8 + 2)) as u8]); // BNE body
    code.extend_from_slice(&[0xEE, 0x00, 0x03]); // INC $0300
    let back = -(code.len() as i32 + 2 - NATIVE.len() as i32);
    code.extend_from_slice(&[0x80, back as i8 as u8]); // BRA to LDX #0

    let mut rom = vec![0u8; 0x2_0000];
    rom[..code.len()].copy_from_slice(&code);
    rom[0x800..0x800 + wait.len()].copy_from_slice(wait);
    for i in 0..PAIRS {
        let (k, l) = pair(i);
        rom[0x2000 + 2 * i..0x2002 + 2 * i].copy_from_slice(&k.to_le_bytes());
        rom[0x2100 + 2 * i..0x2102 + 2 * i].copy_from_slice(&l.to_le_bytes());
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC DSP-1 TEST     ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x16] = 0x03;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    let mut cart = Cartridge::from_bytes(&rom).unwrap();
    cart.dsp.as_mut().unwrap().firmware = Some((DspChip::Dsp1b, firmware()));
    cart
}

fn word(snes: &Snes, addr: u32) -> u16 {
    u16::from_le_bytes([snes.bus.peek(addr), snes.bus.peek(addr + 1)])
}

/// The rounds done, and whether the products in WRAM are all right.
fn results(snes: &Snes) -> (u8, bool) {
    let right = (0..PAIRS).all(|i| {
        let at = 2 * i as u32;
        (word(snes, 0x7E_0100 + at), word(snes, 0x7E_0200 + at)) == product(i)
    });
    (snes.bus.peek(0x7E_0300), right)
}

#[test]
fn the_s_cpu_and_the_firmware_hand_words_over_through_dr() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.run_frame();
    let (rounds, right) = results(&snes);
    assert!(rounds >= 2, "{rounds} rounds in a frame");
    assert!(
        right,
        "the products: {:04X?}",
        (0..PAIRS).map(|i| word(&snes, 0x7E_0100 + 2 * i as u32)).collect::<Vec<_>>()
    );
    let dsp = snes.bus.upd77c25.as_deref().unwrap();
    let cycles = snes.bus.timing.upd77c25_cycles(snes.bus.clock);
    assert!(dsp.r.cycles <= cycles && dsp.r.cycles > cycles / 2, "{} of {cycles} cycles", dsp.r.cycles);
}

#[test]
fn the_reset_button_starts_the_firmware_again() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.run_frame();
    // In the middle of a transfer, some time.
    for _ in 0..777 {
        snes.step();
    }
    snes.reset();
    let dsp = snes.bus.upd77c25.as_deref().unwrap();
    assert_eq!((dsp.r.pc, dsp.r.sr), (0, 0));
    for i in 0..PAIRS as u32 {
        snes.bus.write_access(0x7E_0100 + 2 * i, 0);
    }
    snes.run_frame();
    assert!(results(&snes).1, "the S-CPU and the firmware start over in step");
}

#[test]
fn a_loaded_state_goes_on_with_the_firmware_where_it_was() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.run_frame();
    for _ in 0..1234 {
        snes.step();
    }
    let state = snes.save_state();
    let mut other = Snes::new(&cart(), None).unwrap();
    other.load_state(&state).unwrap();
    assert!(other.save_state() == state, "the state loads as it was saved");
    for _ in 0..3 {
        snes.run_frame();
        other.run_frame();
    }
    assert!(other.save_state() == snes.save_state());
    assert_eq!(results(&other), results(&snes));
    assert!(results(&other).1);
}

#[test]
fn a_board_without_its_firmware_does_not_power_on() {
    let mut cart = cart();
    cart.dsp.as_mut().unwrap().firmware = None;
    let err = Snes::new(&cart, None).unwrap_err();
    assert!(matches!(err, SnesError::NoFirmware(DspChip::Dsp1b)), "{err}");
    assert!(err.to_string().contains("dsp1b.bin"), "{err}");
}
