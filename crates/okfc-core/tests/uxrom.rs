//! Mappers 2 (UxROM), 94 (UN1ROM) and 180 (UxROM with the first bank fixed): bank switching,
//! bus conflicts, save states and Game Genie patches on switchable banks, using a synthetic
//! 128 KiB cartridge.

use okfc_core::Nes;
use okfc_core::arena::Access;
use okfc_core::cart::Cartridge;
use okfc_core::system::RomPatch;

const BANKS: usize = 8;

/// Where a board shows its 16 KiB banks.
#[derive(Clone, Copy, Debug)]
struct Board {
    mapper: u16,
    name: &'static str,
    /// The bank fixed at [`Board::fixed`].
    fixed_bank: usize,
    /// CPU address of the fixed bank.
    fixed: u16,
    /// CPU address of the switchable bank.
    window: u16,
    /// Bit of the written value that the bank number starts at.
    shift: u32,
}

/// Mappers 2 and 94 fix the last bank at $C000, mapper 180 the first at $8000. Mapper 94 takes
/// the bank number from bits 2-4.
const BOARDS: [Board; 3] = [
    Board { mapper: 2, name: "UxROM", fixed_bank: BANKS - 1, fixed: 0xC000, window: 0x8000, shift: 0 },
    Board { mapper: 180, name: "UxROM (first bank fixed)", fixed_bank: 0, fixed: 0x8000, window: 0xC000, shift: 0 },
    Board { mapper: 94, name: "UN1ROM", fixed_bank: BANKS - 1, fixed: 0xC000, window: 0x8000, shift: 2 },
];

impl Board {
    /// The value that selects `bank`.
    fn value(self, bank: u8) -> u8 {
        bank << self.shift
    }

    /// Address of entry `n` of the bank table in the fixed bank, which holds the value that
    /// selects bank `n`.
    fn table(self, n: u8) -> u16 {
        self.fixed + 0x3F00 + u16::from(n)
    }
}

/// NES 2.0 image of `board` with 8 KiB CHR-RAM and vertical mirroring.
fn image(board: Board, prg: &[u8], submapper: u8) -> Cartridge {
    let banks = (prg.len() / 0x4000) as u8;
    let [lo, hi] = [(board.mapper & 0x0F) as u8, (board.mapper >> 4) as u8];
    let mut img =
        vec![b'N', b'E', b'S', 0x1A, banks, 0, lo << 4 | 1, hi << 4 | 0x08, submapper << 4, 0, 0, 0x07, 0, 0, 0, 0];
    img.extend_from_slice(prg);
    Cartridge::from_bytes(&img).unwrap()
}

/// Every bank starts with its number followed by a routine `LDA #$40+bank; STA $0310,X;
/// RTS`, which the switchable bank shows at `window + 1`, and ends with the vectors. The fixed
/// bank holds the test program at `fixed + $2000` and the bank table (`table[n]` holds the value
/// that selects bank `n`, so the bank writes are free of bus conflicts).
fn prg(board: Board) -> Vec<u8> {
    let mut prg = vec![0xEA; BANKS * 0x4000];
    for b in 0..BANKS {
        let bank = &mut prg[b * 0x4000..];
        bank[0] = b as u8;
        bank[1..7].copy_from_slice(&[0xA9, 0x40 + b as u8, 0x9D, 0x10, 0x03, 0x60]);
    }
    let start = board.fixed + 0x2000;
    let at = |offset: u16| (start + offset).to_le_bytes();
    let [table_lo, table_hi] = board.table(0).to_le_bytes();
    let [window_lo, window_hi] = board.window.to_le_bytes();
    let [routine_lo, routine_hi] = (board.window + 1).to_le_bytes();
    let [loop_lo, loop_hi] = at(0x16);
    #[rustfmt::skip]
    let code = [
        0xA2, 0x00,                   // 00 LDX #$00
        0xBD, table_lo, table_hi,     // 02 LDA table,X
        0x9D, table_lo, table_hi,     // 05 STA table,X     ; select bank X
        0xAD, window_lo, window_hi,   // 08 LDA window
        0x9D, 0x00, 0x03,             // 0B STA $0300,X
        0x20, routine_lo, routine_hi, // 0E JSR window+1
        0xE8,                         // 11 INX
        0xE0, BANKS as u8,            // 12 CPX #BANKS
        0xD0, 0xEC,                   // 14 BNE $02
        0x4C, loop_lo, loop_hi,       // 16 JMP $16
        0x40,                         // 19 RTI
    ];
    let fixed = board.fixed_bank * 0x4000;
    prg[fixed + 0x2000..][..code.len()].copy_from_slice(&code);
    for n in 0..=255u8 {
        prg[fixed + 0x3F00 + usize::from(n)] = board.value(n);
    }
    // Vectors: NMI and IRQ -> RTI, reset -> the program.
    let [rti_lo, rti_hi] = at(0x19);
    let [reset_lo, reset_hi] = at(0);
    for bank in prg.chunks_mut(0x4000) {
        bank[0x3FFA..].copy_from_slice(&[rti_lo, rti_hi, reset_lo, reset_hi, rti_lo, rti_hi]);
    }
    prg
}

fn select(nes: &mut Nes, value: u8, addr: u16) {
    nes.bus.write_access(addr, value);
}

#[test]
fn program_switches_banks_and_calls_into_them() {
    for board in BOARDS {
        let mut nes = Nes::new(&image(board, &prg(board), 0)).unwrap();
        assert_eq!(nes.bus.mapper.number(), board.mapper);
        assert_eq!(nes.bus.mapper.name(), board.name);
        // Power-on state: bank 0 in the switchable window.
        assert_eq!(nes.bus.peek(board.window), 0, "{board:?}");
        assert_eq!(nes.bus.peek(board.fixed), board.fixed_bank as u8, "{board:?}");
        let done = board.fixed + 0x2016;
        for _ in 0..10_000 {
            if nes.cpu.pc == done {
                break;
            }
            nes.step();
        }
        assert_eq!(nes.cpu.pc, done, "program did not finish on {board:?}");
        for b in 0..BANKS as u16 {
            assert_eq!(nes.bus.peek(0x0300 + b), b as u8, "bank marker {b} on {board:?}");
            assert_eq!(nes.bus.peek(0x0310 + b), 0x40 + b as u8, "routine in bank {b} on {board:?}");
        }
    }
}

#[test]
fn bus_conflicts_only_on_submapper_2() {
    let board = BOARDS[0];
    // The table's entry 1 holds 1: writing 7 there latches 7 & 1 = 1 with bus conflicts.
    let mut with = Nes::new(&image(board, &prg(board), 2)).unwrap();
    select(&mut with, 7, board.table(1));
    assert_eq!(with.bus.peek(board.window), 1);
    let mut without = Nes::new(&image(board, &prg(board), 0)).unwrap();
    select(&mut without, 7, board.table(1));
    assert_eq!(without.bus.peek(board.window), 7);
    // Bank numbers wrap at the bank count.
    select(&mut without, 9, board.table(9));
    assert_eq!(without.bus.peek(board.window), 1);
}

#[test]
fn mapper_180_always_has_bus_conflicts() {
    let board = BOARDS[1];
    let mut nes = Nes::new(&image(board, &prg(board), 0)).unwrap();
    // The table's entry 1 holds 1: writing 7 there latches 7 & 1 = 1.
    select(&mut nes, 7, board.table(1));
    assert_eq!(nes.bus.peek(0xC000), 1);
    // A write to the switchable bank meets the byte it shows: $C000 holds 1 in bank 1, so
    // writing 6 there latches 6 & 1 = 0.
    select(&mut nes, 6, 0xC000);
    assert_eq!(nes.bus.peek(0xC000), 0);
    // Bank numbers wrap at the bank count, and the first bank stays at $8000.
    select(&mut nes, 9, board.table(9));
    assert_eq!(nes.bus.peek(0xC000), 1);
    assert_eq!(nes.bus.peek(0x8000), 0);
}

#[test]
fn mapper_94_takes_the_bank_from_bits_2_to_4_with_bus_conflicts() {
    let board = BOARDS[2];
    let mut nes = Nes::new(&image(board, &prg(board), 0)).unwrap();
    // The table's entry 5 holds 5 << 2 = $14: writing $FF there latches $14, bank 5.
    select(&mut nes, 0xFF, board.table(5));
    assert_eq!(nes.bus.peek(0x8000), 5);
    // Elsewhere the fixed bank holds $EA: writing $0F latches $0F & $EA = $0A, bank 2.
    select(&mut nes, 0x0F, board.fixed + 0x1000);
    assert_eq!(nes.bus.peek(0x8000), 2);
    // Entry $3F holds $FC: bits 5-7 are not part of the bank number, bank 7.
    select(&mut nes, 0xFF, board.table(0x3F));
    assert_eq!(nes.bus.peek(0x8000), 7);
    assert_eq!(nes.bus.peek(0xC000), BANKS as u8 - 1);
}

#[test]
fn save_state_restores_the_bank() {
    for board in BOARDS {
        let mut nes = Nes::new(&image(board, &prg(board), 0)).unwrap();
        select(&mut nes, board.value(3), board.table(3));
        let state = nes.save_state();
        select(&mut nes, board.value(5), board.table(5));
        assert_eq!(nes.bus.peek(board.window), 5, "{board:?}");
        nes.load_state(&state).unwrap();
        assert_eq!(nes.bus.peek(board.window), 3, "{board:?}");
        assert_eq!(nes.bus.read_access(board.window + 1), 0xA9, "{board:?}");
    }
}

#[test]
fn game_genie_patch_follows_bank_switches() {
    for board in BOARDS {
        let mut nes = Nes::new(&image(board, &prg(board), 0)).unwrap();
        let addr = board.window;
        // Replace the window's first byte with $EE only while bank 3 is mapped (compare value 3).
        nes.set_rom_patches(vec![RomPatch { addr, value: 0xEE, compare: Some(3) }]).unwrap();
        for (bank, expected) in [(3u8, 0xEE), (4, 4), (3, 0xEE), (0, 0)] {
            select(&mut nes, board.value(bank), board.table(bank));
            assert_eq!(nes.bus.arena.access(addr), Access::None, "patched page stays read-protected");
            assert_eq!(nes.bus.read_access(addr), expected, "bank {bank} on {board:?}");
        }
        // Unpatched pages of the switchable bank remain on the fast path.
        assert_eq!(nes.bus.arena.access(addr + 0x1000), Access::Read);
        nes.set_rom_patches(Vec::new()).unwrap();
        assert_eq!(nes.bus.arena.access(addr), Access::Read);
        assert_eq!(nes.bus.read_access(addr), 0);
    }
}
