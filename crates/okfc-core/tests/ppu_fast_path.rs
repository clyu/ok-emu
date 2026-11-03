//! The batched scanline renderer must be indistinguishable from dot-by-dot stepping.

use std::path::PathBuf;

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::input::buttons;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
/// nestest.nes from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other/nestest.nes");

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
    for p in &roms {
        let cart = Cartridge::load(p).unwrap();
        compare(&cart, 200, |_| 0, &p.display().to_string());
    }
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
/// nametables) and AxROM (nametable page switches).
#[derive(Debug, Clone, Copy)]
enum Board {
    Nrom,
    Mmc3,
    Namco163,
    Axrom,
}

impl Board {
    /// A cartridge with random pattern data, and random board registers to write.
    fn cart(self, rng: &mut Rng) -> Cartridge {
        let (flags6, flags7, prg, chr) = match self {
            Board::Nrom => (0x01, 0x00, 1, 0),
            Board::Mmc3 => (0x40, 0x00, 2, 8),
            Board::Namco163 => (0x30, 0x10, 2, 8),
            Board::Axrom => (0x70, 0x00, 2, 0),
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
        }
    }
}

/// Catch-ups that end anywhere in a line, with PPU and board register writes between them
/// (scroll and address writes, rendering and sprite size switched, VRAM and OAM written while
/// rendering, bank switches): the batched PPU must end every one in the state the dot-by-dot
/// PPU does.
#[test]
fn catch_ups_ending_anywhere_match_dot_by_dot() {
    let mut rng = Rng(0x5DEE_CE66_D1CE_4E5B);
    for case in 0..48 {
        let board = [Board::Nrom, Board::Mmc3, Board::Namco163, Board::Axrom][case % 4];
        let cart = board.cart(&mut rng);
        let mut fast = Nes::new(&cart).unwrap();
        let mut slow = Nes::new(&cart).unwrap();
        slow.bus.ppu.fast_path = false;
        let div = fast.bus.timing.ppu_divider;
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
        let oam: Vec<u8> = (0..256).map(|_| rng.byte()).collect();
        for nes in [&mut fast, &mut slow] {
            let b = &mut nes.bus;
            for &(addr, v) in &setup {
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
        }
        for step in 0..600 {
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
            let board_write = if rng.below(4) == 0 { board.register_write(&mut rng) } else { None };
            for nes in [&mut fast, &mut slow] {
                let b = &mut nes.bus;
                let t = b.ppu.master + dots * div;
                b.ppu.run_until(t, &mut b.mapper);
                if let Some((reg, v)) = ppu_write {
                    b.ppu.write_register(0x2000 + reg, v, &mut b.mapper);
                }
                if let Some((addr, v)) = board_write {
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
    }
}
