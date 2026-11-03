//! The $2002 forecast ([`Ppu::status_forecast`]): a read before the forecast time must see
//! the flags the PPU holds now, and over solid background the forecast must be the dot of the
//! sprite 0 hit itself, not just some time before it.
//!
//! Random PPU setups (sprites, sprite size and tables, clipping, scroll, rendering on or off)
//! are run to a random dot; the forecast made there is checked against the PPU stepped dot by
//! dot until a $2002 read would see something else.

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::ppu::Ppu;

const OVERFLOW: u8 = 0x20;
const SPRITE0: u8 = 0x40;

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

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// NROM with 8 KiB of CHR-ROM. In both pattern tables tile 0 is transparent, tile 1 solid,
/// tile 2 has transparent rows and columns, and the others are random.
fn cart(rng: &mut Rng) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut prg = vec![0xEA; 0x4000];
    prg[0x3FFC..].copy_from_slice(&[0x00, 0xC0, 0x00, 0xC0]);
    img.extend_from_slice(&prg);
    let mut chr: Vec<u8> = (0..0x2000).map(|_| rng.byte()).collect();
    for table in [0, 0x1000] {
        chr[table..table + 16].fill(0);
        chr[table + 16..table + 32].fill(0xFF);
        let sparse = [0x00, 0x00, 0x18, 0x3C, 0x00, 0x81, 0x00, 0x10];
        chr[table + 32..table + 40].copy_from_slice(&sparse);
        chr[table + 40..table + 48].fill(0);
    }
    img.extend_from_slice(&chr);
    Cartridge::from_bytes(&img).unwrap()
}

/// What the first change a $2002 read would see was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Sprite0,
    Overflow,
    /// The vblank flag, or a read suppressing it.
    Vblank,
}

/// Step the PPU dot by dot from where it is until a $2002 read would see other flags than
/// now, or would suppress the vblank flag; the master time from which that read sees it.
fn first_change(nes: &mut Nes, limit: u64) -> Option<(u64, Change)> {
    let div = nes.bus.timing.ppu_divider;
    let vblank_line = nes.bus.timing.vblank_scanline as u16;
    let flags = nes.bus.ppu.status & 0xE0;
    while nes.bus.ppu.master < limit {
        let t = nes.bus.ppu.master + div;
        nes.bus.ppu.run_until(t, &mut nes.bus.mapper);
        let ppu: &Ppu = &nes.bus.ppu;
        let now = ppu.status & 0xE0;
        if now != flags {
            let set = now & !flags;
            let change = if set == SPRITE0 {
                Change::Sprite0
            } else if set == OVERFLOW {
                Change::Overflow
            } else {
                Change::Vblank
            };
            return Some((ppu.master, change));
        }
        if (ppu.scanline, ppu.dot) == (vblank_line, 1) {
            return Some((ppu.master, Change::Vblank));
        }
    }
    None
}

#[derive(Default, Debug)]
struct Tally {
    exact_hits: u32,
    early_hits: u32,
    overflows: u32,
    vblanks: u32,
    nothing: u32,
}

/// One random case; `solid` fills the nametables with the solid tile.
fn run_case(rng: &mut Rng, solid: bool, tally: &mut Tally) {
    let mut nes = Nes::new(&cart(rng)).unwrap();
    let div = nes.bus.timing.ppu_divider;
    let frame = 341 * 262 * div;
    let b = &mut nes.bus;
    for addr in 0x2000..0x3000u16 {
        let tile = if solid { 1 } else { [0, 1, 1, 2, 3, rng.byte()][rng.below(6) as usize] };
        b.ppu.poke_vram(&mut b.mapper, addr, tile);
    }
    // Sprite 0 somewhere on screen over solid or sparse tiles, the others random; sometimes
    // a pile of sprites on one band for the overflow flag.
    let mut oam: Vec<u8> = (0..256).map(|_| rng.byte()).collect();
    oam[..4].copy_from_slice(&[
        rng.below(240) as u8,
        [1, 2, 3, rng.byte()][rng.below(4) as usize],
        rng.byte(),
        rng.byte(),
    ]);
    if rng.chance(40) {
        let y = rng.below(232) as u8;
        for n in 1..=rng.below(14) as usize {
            oam[n * 4] = y.wrapping_add(rng.below(6) as u8);
        }
    }
    for (i, &v) in oam.iter().enumerate() {
        b.ppu.poke_oam(i as u8, v);
    }
    let ctrl = rng.byte() & 0x38; // pattern tables, sprite size
    let mask = if rng.chance(85) { 0x18 | (rng.byte() & 0x06) } else { rng.byte() & 0x1E };
    let regs = [(0, ctrl), (6, rng.byte() & 0x0F), (6, rng.byte()), (5, rng.byte()), (5, rng.byte()), (1, mask)];
    for (reg, v) in regs {
        b.ppu.write_register(0x2000 + reg, v, &mut b.mapper);
    }
    // To a random dot within the second frame (the first one has no pre-render line).
    let start = frame + rng.below(frame);
    b.ppu.run_until(start, &mut b.mapper);
    if rng.chance(10) {
        // OAM changed after evaluation (OAM DMA in the middle of a frame).
        for i in 0..8u8 {
            b.ppu.poke_oam(i, rng.byte());
        }
    }
    let forecast = b.ppu.status_forecast(&b.mapper);
    let at = (b.ppu.scanline, b.ppu.dot);
    match first_change(&mut nes, start + 2 * frame) {
        None => tally.nothing += 1,
        Some((t, change)) => {
            assert!(forecast <= t, "late forecast at {at:?}: {forecast} > {t} ({change:?})");
            match change {
                Change::Sprite0 if solid => {
                    assert_eq!(forecast, t, "hit over solid background at {at:?}");
                    tally.exact_hits += 1;
                }
                Change::Sprite0 => tally.early_hits += u32::from(forecast < t),
                // Elsewhere a hit predicted over transparent background may come first.
                Change::Overflow if solid => {
                    assert_eq!(forecast, t, "overflow at {at:?}");
                    tally.overflows += 1;
                }
                Change::Overflow => {}
                Change::Vblank => tally.vblanks += 1,
            }
        }
    }
}

#[test]
fn forecast_is_never_late_and_exact_over_solid_background() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut tally = Tally::default();
    for case in 0..4000 {
        run_case(&mut rng, case % 2 == 0, &mut tally);
    }
    // Every kind of change happened often enough to mean something.
    eprintln!("{tally:?}");
    assert!(tally.exact_hits > 300 && tally.overflows > 100 && tally.vblanks > 300, "{tally:?}");
    assert!(tally.early_hits > 0, "{tally:?}");
}

#[test]
fn forecast_is_zero_on_the_dot_by_dot_path() {
    let mut rng = Rng(1);
    let mut nes = Nes::new(&cart(&mut rng)).unwrap();
    nes.bus.ppu.fast_path = false;
    assert_eq!(nes.bus.ppu.status_forecast(&nes.bus.mapper), 0);
}
