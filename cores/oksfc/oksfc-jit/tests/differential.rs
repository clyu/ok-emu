//! The JIT against the interpreter: random programs of the instructions it compiles run on two
//! consoles, one on each engine, which must be alike after every frame (their whole save
//! states). The programs work in WRAM mostly, but reach registers, ROM and open bus too, and
//! switch the widths and decimal mode, so that blocks leave instructions to the interpreter.
//! They run from ROM, or from WRAM, where they also change their own code.

use oksfc_core::Snes;
use oksfc_core::cart::Cartridge;
use oksfc_jit::{Jit, JitConfig, lockstep};

/// xorshift64*.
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

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

/// A program's code, with the widths of A and X/Y it leaves.
struct Gen<'a> {
    rng: &'a mut Rng,
    code: Vec<u8>,
    m8: bool,
    x8: bool,
    /// Where the code runs, a 24-bit address.
    origin: u32,
    /// It runs in WRAM.
    ram: bool,
}

impl Gen<'_> {
    fn emit(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    /// An immediate operand of the accumulator's width.
    fn imm_m(&mut self) -> Vec<u8> {
        let v = self.rng.byte();
        if self.m8 { vec![v] } else { vec![v, self.rng.byte()] }
    }

    /// A small immediate operand of the index registers' width.
    fn imm_x(&mut self) -> Vec<u8> {
        let v = self.rng.byte() & 0x3F;
        if self.x8 { vec![v] } else { vec![v, 0] }
    }

    /// An absolute address of the data bank, $7F: WRAM.
    fn abs(&mut self) -> [u8; 2] {
        let a = if self.rng.below(16) == 0 { self.rng.next() as u16 } else { self.rng.next() as u16 & 0x1FFF };
        a.to_le_bytes()
    }

    /// A long address: WRAM in bank $7F mostly, else the system banks above their WRAM
    /// (registers, open bus, ROM), never the stack.
    fn long(&mut self) -> [u8; 3] {
        let bank = self.rng.pick(&[0x7F, 0x7F, 0x7F, 0x00, 0x80, 0x01]);
        let a = if bank == 0x7F { self.rng.next() as u16 & 0x1FFF } else { self.rng.next() as u16 | 0x2000 };
        let [lo, hi] = a.to_le_bytes();
        [lo, hi, bank]
    }

    /// One instruction (or a few that belong together).
    fn insn(&mut self) {
        let r = self.rng.below(100);
        let alu = [0x00u8, 0x20, 0x40, 0x60, 0x80, 0xA0, 0xC0, 0xE0];
        match r {
            0..=34 => {
                // The ALU group in its 15 modes (STA has no immediate).
                let base = self.rng.pick(&alu);
                let modes =
                    [0x09u8, 0x05, 0x15, 0x0D, 0x1D, 0x19, 0x0F, 0x1F, 0x12, 0x11, 0x01, 0x07, 0x17, 0x03, 0x13];
                let mode = self.rng.pick(&modes);
                if base == 0x80 && mode == 0x09 {
                    return;
                }
                let op = base | mode;
                let operand: Vec<u8> = match mode {
                    0x09 => self.imm_m(),
                    0x0D | 0x1D | 0x19 => self.abs().to_vec(),
                    0x0F | 0x1F => self.long().to_vec(),
                    0x03 | 0x13 => vec![self.rng.byte() & 0x0F],
                    _ => vec![self.rng.byte()],
                };
                self.emit(&[op]);
                self.emit(&operand);
            }
            35..=44 => {
                // Loads, stores and compares of X and Y, STZ.
                let op = self.rng.pick(&[
                    0xA2u8, 0xA6, 0xAE, 0xB6, 0xBE, 0xA0, 0xA4, 0xAC, 0xB4, 0xBC, 0x86, 0x8E, 0x96, 0x84, 0x8C, 0x94,
                    0xE0, 0xE4, 0xEC, 0xC0, 0xC4, 0xCC, 0x64, 0x74, 0x9C, 0x9E, 0x89, 0x24, 0x2C, 0x34, 0x3C,
                ]);
                self.emit(&[op]);
                match op {
                    0xA2 | 0xA0 | 0xE0 | 0xC0 => {
                        let v = self.imm_x();
                        self.emit(&v);
                    }
                    0x89 => {
                        let v = self.imm_m();
                        self.emit(&v);
                    }
                    0xAE | 0xBE | 0xAC | 0xBC | 0x8E | 0x8C | 0xEC | 0xCC | 0x9C | 0x9E | 0x2C | 0x3C => {
                        let a = self.abs();
                        self.emit(&a);
                    }
                    _ => {
                        let b = self.rng.byte();
                        self.emit(&[b]);
                    }
                }
            }
            45..=54 => {
                // Read-modify-write of memory and of A.
                let op = self.rng.pick(&[
                    0x06u8, 0x0E, 0x16, 0x1E, 0x26, 0x2E, 0x36, 0x3E, 0x46, 0x4E, 0x56, 0x5E, 0x66, 0x6E, 0x76, 0x7E,
                    0xC6, 0xCE, 0xD6, 0xDE, 0xE6, 0xEE, 0xF6, 0xFE, 0x04, 0x0C, 0x14, 0x1C, 0x0A, 0x2A, 0x4A, 0x6A,
                    0x1A, 0x3A,
                ]);
                self.emit(&[op]);
                if op & 0x0F == 0x0E || op & 0x0F == 0x0C {
                    let a = self.abs();
                    self.emit(&a);
                } else if op & 0x0F != 0x0A {
                    let b = self.rng.byte();
                    self.emit(&[b]);
                }
            }
            55..=64 => {
                // Implied: increments, transfers, flags.
                let op = self.rng.pick(&[
                    0xE8u8, 0xC8, 0xCA, 0x88, 0xAA, 0xA8, 0x8A, 0x98, 0x9B, 0xBB, 0xBA, 0x3B, 0x7B, 0xEB, 0x18, 0x38,
                    0xB8, 0xD8, 0xEA,
                ]);
                self.emit(&[op]);
                // Keep X and Y small, so that indexing stays in WRAM mostly.
                if matches!(op, 0xAA | 0xA8 | 0xBA | 0x9B | 0xBB) {
                    self.emit(&[0xA2, 0x05]);
                    if !self.x8 {
                        self.emit(&[0x00]);
                    }
                }
            }
            65..=69 => {
                // REP and SEP of the widths, carry and decimal mode.
                let v = self.rng.pick(&[0x20u8, 0x10, 0x30, 0x01, 0x08, 0xC3]);
                let set = self.rng.below(2) == 0;
                self.emit(&[if set { 0xE2 } else { 0xC2 }, v]);
                if v & 0x20 != 0 {
                    self.m8 = set;
                }
                if v & 0x10 != 0 {
                    self.x8 = set;
                }
            }
            70..=79 => {
                // A push and a pull, balanced.
                let push = self.rng.pick(&[0x48u8, 0xDA, 0x5A, 0x08, 0x8B, 0x0B, 0x4B, 0xF4, 0xD4, 0x62]);
                let size = match push {
                    0x48 => u8::from(!self.m8) + 1,
                    0xDA | 0x5A => u8::from(!self.x8) + 1,
                    0x0B | 0xF4 | 0xD4 | 0x62 => 2,
                    _ => 1,
                };
                self.emit(&[push]);
                match push {
                    0xF4 | 0x62 => {
                        let w = [self.rng.byte(), self.rng.byte()];
                        self.emit(&w);
                    }
                    0xD4 => {
                        let b = self.rng.byte();
                        self.emit(&[b]);
                    }
                    _ => {}
                }
                // Pull as many bytes: PLA, PLX or PLY of the width that fits, else PLA with the
                // accumulator's width switched for it.
                match (size, self.m8, self.x8) {
                    (1, true, _) | (2, false, _) => self.emit(&[0x68]),
                    (1, _, true) => self.emit(&[0xFA]),
                    (2, _, false) => self.emit(&[0x7A]),
                    (1, false, false) => self.emit(&[0xE2, 0x20, 0x68, 0xC2, 0x20]),
                    _ => self.emit(&[0xC2, 0x20, 0x68, 0xE2, 0x20]),
                }
                // PLD may have made D anything: back to a WRAM page.
                self.emit(&[0xF4, 0x40, 0x01, 0x2B]);
            }
            80..=89 => {
                // A forward branch over an INX.
                let op = self.rng.pick(&[0x10u8, 0x30, 0x50, 0x70, 0x90, 0xB0, 0xD0, 0xF0, 0x80]);
                self.emit(&[op, 0x01, 0xE8]);
            }
            90..=94 => {
                // A call of the subroutine at $9000 (INY; RTS), or at $00:9100 by JSL (DEY; RTL).
                if self.rng.below(2) == 0 {
                    self.emit(&[0x20, 0x00, 0x90]);
                } else {
                    self.emit(&[0x22, 0x00, 0x91, 0x00]);
                }
            }
            95..=97 => {
                // A long jump to the next instruction, through a BRL or a JML.
                if self.rng.below(2) == 0 {
                    self.emit(&[0x82, 0x00, 0x00]);
                } else {
                    let next = self.origin + self.code.len() as u32 + 4;
                    self.emit(&[0x5C, next as u8, (next >> 8) as u8, (next >> 16) as u8]);
                }
            }
            _ if self.ram && self.rng.below(2) == 0 => {
                // Code that changes itself: STA into the operand of the LDA # after it, of the
                // accumulator's width.
                let operand = self.origin + self.code.len() as u32 + 5;
                self.emit(&[0x8F, operand as u8, (operand >> 8) as u8, (operand >> 16) as u8, 0xA9]);
                let v = self.imm_m();
                self.emit(&v);
            }
            _ => {
                // An instruction of the interpreter's.
                let op = self.rng.pick(&[0x78u8, 0x58, 0xEA]);
                self.emit(&[op]);
            }
        }
    }
}

/// Native mode, 16-bit registers, the stack at $1F00, DB $7F (where pointers into WRAM do not
/// reach the stack), D $0140.
const PRELUDE: &[u8] = &[
    0x18, 0xFB, // CLC; XCE
    0xC2, 0x30, // REP #$30
    0xA2, 0x00, 0x1F, // LDX #$1F00
    0x9A, // TXS
    0xF4, 0x7F, 0x7F, // PEA $7F7F
    0xAB, 0xAB, // PLB; PLB
    0xF4, 0x40, 0x01, // PEA $0140
    0x2B, // PLD
];

/// Where programs in WRAM run, and where ROM holds them.
const RAM_ORIGIN: u32 = 0x7E_2000;
const RAM_BODY_IN_ROM: usize = 0x2000;

/// A LoROM image of the program from seed `seed`, which runs in ROM or in `ram`.
fn program(seed: u64, ram: bool) -> Cartridge {
    let mut rng = Rng(seed | 1);
    let origin = if ram { RAM_ORIGIN } else { 0x8000 + PRELUDE.len() as u32 };
    let mut g = Gen { rng: &mut rng, code: Vec::new(), m8: false, x8: false, origin, ram };
    for _ in 0..120 {
        g.insn();
    }
    let mut rom = vec![0u8; 0x2_0000];
    let mut body = g.code;
    // Back to 16-bit registers, and around again.
    body.extend_from_slice(&[0xC2, 0x30, 0x4C, origin as u8, (origin >> 8) as u8]);
    assert!(body.len() < 0x1000, "{} bytes", body.len());
    let mut code = PRELUDE.to_vec();
    if ram {
        // MVN copies the body to WRAM, and INY; RTS to $7E:9000 for JSR $9000 there; MVN
        // leaves DB the destination's bank.
        let n = body.len() as u16 - 1;
        code.extend_from_slice(&[0xA2, 0x00, 0xA0, 0xA0, 0x00, 0x20, 0xA9, n as u8, (n >> 8) as u8, 0x54, 0x7E, 0x00]);
        code.extend_from_slice(&[0xA2, 0x00, 0x90, 0xA0, 0x00, 0x90, 0xA9, 0x01, 0x00, 0x54, 0x7E, 0x00]);
        code.extend_from_slice(&[0xF4, 0x7F, 0x7F, 0xAB, 0xAB, 0x5C, 0x00, 0x20, 0x7E]);
        rom[RAM_BODY_IN_ROM..RAM_BODY_IN_ROM + body.len()].copy_from_slice(&body);
    } else {
        code.extend_from_slice(&body);
    }
    rom[..code.len()].copy_from_slice(&code);
    rom[0x1000..0x1002].copy_from_slice(&[0xC8, 0x60]);
    rom[0x1100..0x1102].copy_from_slice(&[0x88, 0x6B]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT DIFF       ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn random_programs_run_alike_on_both_engines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let (mut compiled, mut modified) = (0, 0);
    for (seed, ram) in (1..=60u64).flat_map(|seed| [(seed, false), (seed, true)]) {
        let cart = program(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), ram);
        let mut interp = Snes::new(&cart, None).unwrap();
        let mut jitted = Snes::new(&cart, None).unwrap();
        let mut jit = Jit::new(JitConfig::default()).unwrap();
        for frame in 0..8 {
            interp.run_frame();
            jit.run_frame(&mut jitted);
            if interp.save_state() != jitted.save_state() {
                panic!(
                    "seed {seed} (in RAM: {ram}), frame {frame}: the consoles differ\n  interpreter: {:?} clock {} mdr {:02X}\n  JIT:         {:?} clock {} mdr {:02X}",
                    interp.cpu, interp.bus.clock, interp.bus.mdr, jitted.cpu, jitted.bus.clock, jitted.bus.mdr
                );
            }
        }
        compiled += jit.stats().dispatches;
        modified += jit.stats().self_modified;
    }
    assert!(compiled > 1000, "compiled code ran {compiled} times");
    assert!(modified > 100, "{modified} blocks in RAM changed");
}

/// The same programs without links, compared with the interpreter after every block: a
/// difference that later code would hide still shows.
#[test]
fn random_programs_run_alike_block_by_block() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    for (seed, ram) in (1..=20u64).flat_map(|seed| [(seed, false), (seed, true)]) {
        let cart = program(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), ram);
        let mut interp = Snes::new(&cart, None).unwrap();
        let mut jitted = Snes::new(&cart, None).unwrap();
        let mut jit = Jit::new(JitConfig { linking: false }).unwrap();
        for frame in 0..4 {
            if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
                panic!("seed {seed} (in RAM: {ram}), frame {frame}: {detail}");
            }
        }
        assert!(interp.save_state() == jitted.save_state(), "seed {seed}: the consoles differ after their frames");
        assert_eq!(jit.stats().links, 0);
    }
}
