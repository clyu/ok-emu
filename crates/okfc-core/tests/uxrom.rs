//! Mapper 2 (UxROM): bank switching, bus conflicts, save states and Game Genie patches on
//! switchable banks, using a synthetic 128 KiB cartridge.

use okfc_core::Nes;
use okfc_core::arena::Access;
use okfc_core::cart::Cartridge;
use okfc_core::system::RomPatch;

const BANKS: usize = 8;

/// NES 2.0 UxROM image with 8 KiB CHR-RAM and vertical mirroring.
fn image(prg: &[u8], submapper: u8) -> Cartridge {
    let banks = (prg.len() / 0x4000) as u8;
    let mut img = vec![b'N', b'E', b'S', 0x1A, banks, 0, 0x21, 0x08, submapper << 4, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// Every bank starts with its number followed by a routine `LDA #$40+bank; STA $0310,X;
/// RTS` at $8001. The fixed (last) bank holds the test program at $E000 and a bank table at
/// $FF00 (`table[n] = n`, so the bank writes are free of bus conflicts).
fn prg() -> Vec<u8> {
    let mut prg = vec![0xEA; BANKS * 0x4000];
    for b in 0..BANKS {
        let bank = &mut prg[b * 0x4000..];
        bank[0] = b as u8;
        bank[1..7].copy_from_slice(&[0xA9, 0x40 + b as u8, 0x9D, 0x10, 0x03, 0x60]);
    }
    let fixed = (BANKS - 1) * 0x4000;
    let code = [
        0xA2,
        0x00, // E000 LDX #$00
        0xBD,
        0x00,
        0xFF, // E002 LDA $FF00,X
        0x9D,
        0x00,
        0xFF, // E005 STA $FF00,X   ; select bank X
        0xAD,
        0x00,
        0x80, // E008 LDA $8000
        0x9D,
        0x00,
        0x03, // E00B STA $0300,X
        0x20,
        0x01,
        0x80, // E00E JSR $8001
        0xE8, // E011 INX
        0xE0,
        BANKS as u8, // E012 CPX #BANKS
        0xD0,
        0xEC, // E014 BNE $E002
        0x4C,
        0x16,
        0xE0, // E016 JMP $E016
        0x40, // E019 RTI
    ];
    prg[fixed + 0x2000..][..code.len()].copy_from_slice(&code);
    for n in 0..=255u8 {
        prg[fixed + 0x3F00 + usize::from(n)] = n;
    }
    // Vectors: NMI and IRQ -> RTI, reset -> $E000.
    prg[fixed + 0x3FFA..].copy_from_slice(&[0x19, 0xE0, 0x00, 0xE0, 0x19, 0xE0]);
    prg
}

fn select(nes: &mut Nes, value: u8, addr: u16) {
    nes.bus.write_access(addr, value);
}

#[test]
fn program_switches_banks_and_calls_into_them() {
    let mut nes = Nes::new(&image(&prg(), 0)).unwrap();
    assert_eq!(nes.bus.mapper.number(), 2);
    assert_eq!(nes.bus.mapper.name(), "UxROM");
    // Power-on state: bank 0 at $8000, last bank fixed at $C000.
    assert_eq!(nes.bus.peek(0x8000), 0);
    assert_eq!(nes.bus.peek(0xC000), (BANKS - 1) as u8);
    for _ in 0..10_000 {
        if nes.cpu.pc == 0xE016 {
            break;
        }
        nes.step();
    }
    assert_eq!(nes.cpu.pc, 0xE016, "program did not finish");
    for b in 0..BANKS as u16 {
        assert_eq!(nes.bus.peek(0x0300 + b), b as u8, "bank marker {b}");
        assert_eq!(nes.bus.peek(0x0310 + b), 0x40 + b as u8, "routine in bank {b}");
    }
}

#[test]
fn bus_conflicts_only_on_submapper_2() {
    // $FF01 holds 1: writing 7 there latches 7 & 1 = 1 with bus conflicts.
    let mut with = Nes::new(&image(&prg(), 2)).unwrap();
    select(&mut with, 7, 0xFF01);
    assert_eq!(with.bus.peek(0x8000), 1);
    let mut without = Nes::new(&image(&prg(), 0)).unwrap();
    select(&mut without, 7, 0xFF01);
    assert_eq!(without.bus.peek(0x8000), 7);
    // Bank numbers wrap at the bank count.
    select(&mut without, 9, 0xFF09);
    assert_eq!(without.bus.peek(0x8000), 1);
}

#[test]
fn save_state_restores_the_bank() {
    let mut nes = Nes::new(&image(&prg(), 0)).unwrap();
    select(&mut nes, 3, 0xFF03);
    let state = nes.save_state();
    select(&mut nes, 5, 0xFF05);
    assert_eq!(nes.bus.peek(0x8000), 5);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.peek(0x8000), 3);
    assert_eq!(nes.bus.read_access(0x8001), 0xA9);
}

#[test]
fn game_genie_patch_follows_bank_switches() {
    let mut nes = Nes::new(&image(&prg(), 0)).unwrap();
    // Replace $8000 with $EE only while bank 3 is mapped (compare value 3).
    nes.set_rom_patches(vec![RomPatch { addr: 0x8000, value: 0xEE, compare: Some(3) }]).unwrap();
    for (bank, expected) in [(3u8, 0xEE), (4, 4), (3, 0xEE), (0, 0)] {
        select(&mut nes, bank, 0xFF00 + u16::from(bank));
        assert_eq!(nes.bus.arena.access(0x8000), Access::None, "patched page stays read-protected");
        assert_eq!(nes.bus.read_access(0x8000), expected, "bank {bank}");
    }
    // Unpatched pages of the switchable bank remain on the fast path.
    assert_eq!(nes.bus.arena.access(0x9000), Access::Read);
    nes.set_rom_patches(Vec::new()).unwrap();
    assert_eq!(nes.bus.arena.access(0x8000), Access::Read);
    assert_eq!(nes.bus.read_access(0x8000), 0);
}
