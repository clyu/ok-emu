//! The batched scanline renderer must be indistinguishable from dot-by-dot stepping.

use std::path::PathBuf;

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::input::buttons;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
/// nestest.nes from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/roms/external/visual/other/nestest.nes");

fn compare(cart: &Cartridge, frames: u64, input: impl Fn(u64) -> u8, what: &str) {
    let mut fast = Nes::new(cart).unwrap();
    let mut slow = Nes::new(cart).unwrap();
    slow.bus.ppu.fast_path = false;
    for frame in 0..frames {
        fast.set_buttons(0, input(frame));
        slow.set_buttons(0, input(frame));
        fast.run_frame();
        slow.run_frame();
        // $2002 reads may leave the batched PPU behind (it catches up when that matters).
        fast.bus.sync_ppu();
        slow.bus.sync_ppu();
        assert!(fast.frame_buffer() == slow.frame_buffer(), "{what}: frame {frame} pixels differ");
        assert!(fast.save_state() == slow.save_state(), "{what}: frame {frame} state differs");
    }
}

#[test]
fn nestest_screens() {
    if !std::path::Path::new(NESTEST).exists() {
        eprintln!("skipping: {NESTEST} not found (run scripts/fetch-test-roms.sh)");
        return;
    }
    let cart = Cartridge::load(NESTEST).unwrap();
    let input = |f: u64| match f {
        60..=64 => buttons::START,
        200..=204 => buttons::SELECT,
        240..=244 => buttons::START,
        _ => 0,
    };
    compare(&cart, 400, input, "nestest");
}

#[test]
fn test_roms() {
    let dir = PathBuf::from(format!("{ROOT}/tests/roms/external"));
    let mut roms = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("nes")) {
                roms.push(p);
            }
        }
    }
    if roms.is_empty() {
        eprintln!("skipping: run scripts/fetch-test-roms.sh to enable");
        return;
    }
    roms.sort();
    ok_test::each(&roms, |p| {
        let cart = Cartridge::load(p).unwrap();
        compare(&cart, 200, |_| 0, &p.display().to_string());
    });
}

/// xorshift64* generator, so that the cases are the same in every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

/// Boards whose partial lines render differently in batches: plain CHR-RAM, the MMC3 (A12
/// edges for its IRQ counter), the Namco 163 (CIRAM in the pattern tables, CHR in the
/// nametables), AxROM (nametable page switches), the MMC5 (it watches the reads for its
/// scanline counter and substitutes them) and the VRC6 (CHR in the nametables).
#[derive(Debug, Clone, Copy)]
enum Board {
    Nrom,
    Mmc3,
    Namco163,
    Axrom,
    Mmc5,
    Vrc6,
}

impl Board {
    /// A cartridge with random pattern data, and random board registers to write.
    fn cart(self, rng: &mut Rng) -> Cartridge {
        let (flags6, flags7, prg, chr) = match self {
            Board::Nrom => (0x01, 0x00, 1, 0),
            Board::Mmc3 => (0x40, 0x00, 2, 8),
            Board::Namco163 => (0x30, 0x10, 2, 8),
            Board::Axrom => (0x70, 0x00, 2, 0),
            Board::Mmc5 => (0x50, 0x00, 2, 8),
            Board::Vrc6 => (0x80, 0x10, 2, 8),
        };
        let mut img = vec![b'N', b'E', b'S', 0x1A, prg, chr, flags6, flags7, 0, 0, 0, 0, 0, 0, 0, 0];
        img.extend(std::iter::repeat_n(0xEA, usize::from(prg) * 0x4000));
        img.extend((0..usize::from(chr) * 0x2000).map(|_| rng.byte()));
        Cartridge::from_bytes(&img).unwrap()
    }

    fn register_write(self, rng: &mut Rng) -> Option<(u16, u8)> {
        let v = rng.byte();
        match self {
            Board::Nrom => None,
            // Bank select/data, mirroring, IRQ latch/reload/enable.
            Board::Mmc3 => Some(([0x8000, 0x8001, 0xA000, 0xC000, 0xC001, 0xE001][rng.below(6) as usize], v)),
            // CHR and nametable registers, CIRAM enables ($E800).
            Board::Namco163 => {
                let reg =
                    [0x8000, 0x8800, 0x9000, 0x9800, 0xA000, 0xB800, 0xC000, 0xD800, 0xE800][rng.below(9) as usize];
                let v = if rng.below(2) == 0 { 0xE0 | (v & 1) } else { v };
                Some((reg, v))
            }
            Board::Axrom => Some((0x8000, v)),
            Board::Mmc5 => Some(match rng.below(12) {
                // Mostly ExRAM mode 1 (extended attributes), all nametables in CIRAM and no
                // split, the board's own batched case; then the others.
                0 | 1 => (0x5104, if rng.below(2) == 0 { 1 } else { v }),
                2 | 3 => (0x5105, [0x44, 0x50, 0x00, v][rng.below(4) as usize]),
                4 => (0x5200, if rng.below(3) == 0 { v } else { v & 0x7F }),
                5 => ([0x5201, 0x5202, 0x5203, 0x5106, 0x5107][rng.below(5) as usize], v),
                6 => (0x5101, v),
                7 => (0x5130, v),
                8 | 9 => (0x5120 + rng.below(12) as u16, v),
                // Written as is during the frame, as 0 outside it.
                _ => (0x5C00 + rng.below(0x400) as u16, v),
            }),
            // The PPU banking style, half the time with CHR in the nametables, and R0-R7.
            Board::Vrc6 => Some(match rng.below(3) {
                0 => (0xB003, v),
                _ => ([0xD000, 0xD001, 0xD002, 0xD003, 0xE000, 0xE001, 0xE002, 0xE003][rng.below(8) as usize], v),
            }),
        }
    }
}

/// A case of [`catch_ups_ending_anywhere_match_dot_by_dot`], drawn before any of them runs, as
/// they all come from one generator.
struct Case {
    number: usize,
    board: Board,
    cart: Cartridge,
    /// VRAM and palette addresses and what they hold.
    setup: Vec<(u16, u8)>,
    oam: Vec<u8>,
    exram: Vec<u8>,
    steps: Vec<Step>,
}

struct Step {
    /// How far the catch-up goes.
    dots: u64,
    /// The register ($2000 + n) and board register written after it.
    ppu_write: Option<(u16, u8)>,
    board_write: Option<(u16, u8)>,
}

impl Case {
    fn new(number: usize, rng: &mut Rng) -> Self {
        let board = [Board::Nrom, Board::Mmc3, Board::Namco163, Board::Axrom, Board::Mmc5, Board::Vrc6][number % 6];
        let cart = board.cart(rng);
        let mut setup = Vec::new();
        for addr in (0x0000..0x2000).step_by(3) {
            setup.push((addr, rng.byte()));
        }
        for addr in 0x2000..0x3000 {
            setup.push((addr, rng.byte()));
        }
        for addr in 0x3F00..0x3F20 {
            setup.push((addr, rng.byte()));
        }
        let oam = (0..256).map(|_| rng.byte()).collect();
        let exram = (0..0x400).map(|_| rng.byte()).collect();
        let steps = (0..600).map(|_| Step::new(board, rng)).collect();
        Self { number, board, cart, setup, oam, exram, steps }
    }
}

impl Step {
    fn new(board: Board, rng: &mut Rng) -> Self {
        let dots = match rng.below(4) {
            0 => rng.below(8),
            1 => rng.below(64),
            2 => rng.below(400),
            _ => rng.below(3000),
        } + 1;
        let ppu_write = match rng.below(10) {
            0..=2 => None,
            3 => Some((0, rng.byte() & 0x3F)),
            4 => Some((1, if rng.below(4) == 0 { rng.byte() } else { 0x18 | (rng.byte() & 0xE6) })),
            5 | 6 => Some((5, rng.byte())),
            7 => Some((6, rng.byte())),
            8 => Some((7, rng.byte())),
            _ => Some(([3, 4][rng.below(2) as usize], rng.byte())),
        };
        let board_write = if rng.below(4) == 0 { board.register_write(rng) } else { None };
        Self { dots, ppu_write, board_write }
    }
}

/// Catch-ups that end anywhere in a line, with PPU and board register writes between them
/// (scroll and address writes, rendering and sprite size switched, VRAM and OAM written while
/// rendering, bank switches): the batched PPU must end every one in the state the dot-by-dot
/// PPU does.
#[test]
fn catch_ups_ending_anywhere_match_dot_by_dot() {
    let mut rng = Rng(0x5DEE_CE66_D1CE_4E5B);
    let cases: Vec<Case> = (0..72).map(|number| Case::new(number, &mut rng)).collect();
    ok_test::each(&cases, |Case { number: case, board, cart, setup, oam, exram, steps }| {
        let mut fast = Nes::new(cart).unwrap();
        let mut slow = Nes::new(cart).unwrap();
        slow.bus.ppu.fast_path = false;
        let div = fast.bus.timing.ppu_divider;
        for nes in [&mut fast, &mut slow] {
            let b = &mut nes.bus;
            for &(addr, v) in setup {
                b.ppu.poke_vram(&mut b.mapper, addr, v);
            }
            for (i, &v) in oam.iter().enumerate() {
                b.ppu.poke_oam(i as u8, v);
            }
            if let Board::Mmc3 = board {
                // IRQ every few lines, so that it fires during the run.
                for (addr, v) in [(0xC000, 3), (0xC001, 0), (0xE001, 0)] {
                    b.mapper.cpu_write(&mut b.arena, addr, v, false);
                }
            }
            if let Board::Mmc5 = board {
                // ExRAM written in mode 2, then extended attributes; IRQ at line 3.
                b.mapper.cpu_write(&mut b.arena, 0x5104, 2, false);
                for (i, &v) in exram.iter().enumerate() {
                    b.mapper.cpu_write(&mut b.arena, 0x5C00 + i as u16, v, false);
                }
                for (addr, v) in [(0x5104, 1), (0x5203, 3), (0x5204, 0x80)] {
                    b.mapper.cpu_write(&mut b.arena, addr, v, false);
                }
            }
        }
        for (step, &Step { dots, ppu_write, board_write }) in steps.iter().enumerate() {
            for nes in [&mut fast, &mut slow] {
                let b = &mut nes.bus;
                let t = b.ppu.master + dots * div;
                b.ppu.run_until(t, &mut b.mapper);
                // As the console makes them (the MMC5 hears $2000 and $2001 on the CPU bus).
                if let Some((reg, v)) = ppu_write {
                    b.ppu.write_register(0x2000 + reg, v, &mut b.mapper);
                    if reg <= 1 {
                        b.mapper.ppu_register_write(0x2000 + reg, v);
                    }
                }
                if let Some((addr, v)) = board_write {
                    b.mapper.sync_ppu_bus(b.ppu.dot_clock());
                    b.mapper.cpu_write(&mut b.arena, addr, v, false);
                }
            }
            let at = (fast.bus.ppu.scanline, fast.bus.ppu.dot);
            assert!(
                fast.save_state() == slow.save_state(),
                "{board:?} case {case} step {step}: state differs at {at:?}"
            );
        }
        assert!(fast.frame_buffer() == slow.frame_buffer(), "{board:?} case {case}: pixels differ");
    });
}

/// A $2002 read keeps its forecast for the reads after it, but a CHR bank switch in between
/// can make sprite 0 hit where it could not before. A CNROM program reads $2002 with sprite 0
/// transparent in bank 0, switches to bank 1 where it is solid, polls for the hit and turns
/// rendering off when it sees it, so a late hit shows in the picture.
#[test]
fn chr_switch_after_a_status_read_brings_the_hit_forward() {
    let mut img = vec![b'N', b'E', b'S', 0x1A, 1, 2, 0x30, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut prg = vec![0xEA; 0x4000];
    #[rustfmt::skip]
    let code = [
        0x78, 0xD8, 0xA2, 0xFF, 0x9A,           // C000 SEI CLD LDX #$FF TXS
        0x2C, 0x02, 0x20,                       // C005 BIT $2002
        0x2C, 0x02, 0x20, 0x10, 0xFB,           // C008 BIT $2002 BPL C008
        0x2C, 0x02, 0x20, 0x10, 0xFB,           // C00D BIT $2002 BPL C00D
        0xA9, 0x00, 0x8D, 0x03, 0x20,           // C012 LDA #0 STA $2003
        0xA9, 0xF0, 0xA2, 0x00,                 // C017 LDA #$F0 LDX #0
        0x8D, 0x04, 0x20, 0xCA, 0xD0, 0xFA,     // C01B STA $2004 DEX BNE C01B ; all sprites off
        0xA9, 0x00, 0x8D, 0x03, 0x20,           // C021 LDA #0 STA $2003       ; (no overflow)
        0xA9, 0x60, 0x8D, 0x04, 0x20,           // C026 sprite 0: Y $60
        0xA9, 0x01, 0x8D, 0x04, 0x20,           // C02B tile 1
        0xA9, 0x00, 0x8D, 0x04, 0x20,           // C030 attributes 0
        0xA9, 0x40, 0x8D, 0x04, 0x20,           // C035 X $40
        0xA9, 0x1E, 0x8D, 0x01, 0x20,           // C03A LDA #$1E STA $2001
        0x2C, 0x02, 0x20, 0x10, 0xFB,           // C03F BIT $2002 BPL C03F ; vblank
        0xA9, 0x1E, 0x8D, 0x01, 0x20,           // C044 LDA #$1E STA $2001
        0xA9, 0x00, 0x8D, 0x00, 0x80,           // C049 LDA #0 STA $8000    ; CHR bank 0
        0xA2, 0x00,                             // C04E LDX #0
        0xAD, 0x02, 0x20, 0xCA, 0xD0, 0xFA,     // C050 LDA $2002 DEX BNE C050
        0xA0, 0x00, 0x88, 0xD0, 0xFD,           // C056 LDY #0 DEY BNE C058 ; to line ~10
        0xAD, 0x02, 0x20,                       // C05B LDA $2002           ; no hit possible
        0xA9, 0x01, 0x8D, 0x00, 0x80,           // C05E LDA #1 STA $8000    ; CHR bank 1
        0xAD, 0x02, 0x20, 0x29, 0x40, 0xF0, 0xF9, // C063 LDA $2002 AND #$40 BEQ C063
        0xA9, 0x00, 0x8D, 0x01, 0x20,           // C06A LDA #0 STA $2001    ; the picture shows
        0xE6, 0x10,                             // C06F INC $10             ; when the hit was seen
        0x4C, 0x3F, 0xC0,                       // C071 JMP C03F
    ];
    prg[..code.len()].copy_from_slice(&code);
    prg[0x3FFA..].copy_from_slice(&[0x00, 0xC0, 0x00, 0xC0, 0x00, 0xC0]);
    img.extend_from_slice(&prg);
    // Background tile 0 is solid in both banks; sprite tile 1 only in bank 1.
    let mut chr = vec![0u8; 0x4000];
    for table in [0x0000, 0x1000, 0x2000, 0x3000] {
        chr[table..table + 16].fill(0xFF);
    }
    for table in [0x2000, 0x3000] {
        chr[table + 16..table + 32].fill(0xFF);
    }
    img.extend_from_slice(&chr);
    let cart = Cartridge::from_bytes(&img).unwrap();
    compare(&cart, 12, |_| 0, "CHR switch between $2002 reads");
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..12 {
        nes.run_frame();
    }
    assert!(nes.bus.peek(0x10) >= 8, "sprite 0 should hit every frame");
}
