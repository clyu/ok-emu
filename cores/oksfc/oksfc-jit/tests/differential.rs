//! The JIT against the interpreter: random programs of the instructions it compiles run on two
//! consoles, one on each engine, which must be alike after every frame (their whole save
//! states). The programs work in WRAM mostly, but reach registers, ROM and open bus too, and
//! switch the widths and decimal mode, so that blocks leave instructions to the interpreter.
//! They run from ROM, or from WRAM, where they also change their own code.

use oksfc_core::Snes;
use oksfc_core::cart::{Cartridge, DspChip};
use oksfc_core::upd77c25::Firmware;
use oksfc_core::upd77c25::asm::{alu, brch, dst, jp, mov, op, p, src};
use oksfc_core::watch::BusWatch;
use oksfc_jit::{Dispatched, Jit, JitConfig, lockstep};

/// The JIT with the most code run compiled: as games run it, but that it compiles code the first
/// time it runs; and with blocks that do not jump to each other either, which comparing the
/// consoles after each needs ([`lockstep`]).
const LINKED: JitConfig = JitConfig { linking: true, eager: true };
const UNLINKED: JitConfig = JitConfig { linking: false, eager: true };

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

/// MVN, or MVP if `down`, of `n` bytes from `from` to `to`, 24-bit addresses, with C, X and Y
/// loaded for it; the widths are `m8` and `x8`, and stay. It leaves DB at the bank of `to`.
fn block_move(down: bool, from: u32, to: u32, n: u16, (m8, x8): (bool, bool)) -> Vec<u8> {
    let load = |op: u8, v: u16, w8: bool| if w8 { vec![op, v as u8] } else { vec![op, v as u8, (v >> 8) as u8] };
    // REP #$20 / LDA #n-1 / SEP #$20, if A has 8 bits / LDX #from / LDY #to / MVN or MVP
    let count = [vec![0xC2, 0x20], load(0xA9, n - 1, false), if m8 { vec![0xE2, 0x20] } else { vec![] }].concat();
    let op = if down { 0x44 } else { 0x54 };
    let moves = vec![op, (to >> 16) as u8, (from >> 16) as u8];
    [count, load(0xA2, from as u16, x8), load(0xA0, to as u16, x8), moves].concat()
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

    /// A block move of up to 40 bytes: from WRAM, ROM or anything else to the data bank, or now
    /// and then to anything; or over the byte before it, which fills. In WRAM, also of what
    /// follows into the banks of the move itself, or into the operand of an instruction after
    /// it.
    fn block_move(&mut self) {
        let (down, n) = (self.rng.below(4) == 0, 1 + self.rng.below(40) as u16);
        let anything = u32::from_le_bytes([&self.long()[..], &[0]].concat().try_into().unwrap());
        let wram = |rng: &mut Rng| 0x7F_0000 | rng.next() as u32 & 0x1FFF;
        let to = if self.rng.below(8) == 0 { anything } else { wram(self.rng) };
        let from = match self.rng.below(4) {
            0 => to & 0xFF_0000 | if down { to + 1 } else { to.wrapping_sub(1) } & 0xFFFF,
            1 => self.rng.pick(&[0x00_8000, 0x80_8000, 0x01_8000]) | self.rng.next() as u32 & 0x7FFF,
            2 => anything,
            _ => wram(self.rng),
        };
        let widths = (self.m8, self.x8);
        let mut code = block_move(down, from, to, n, widths);
        if self.ram && !self.x8 && self.rng.below(3) == 0 {
            // The move's own banks, or the operand of the LDA # after it and what follows it.
            let end = self.origin + (self.code.len() + code.len()) as u32;
            let to = self.rng.pick(&[end - 2, end + 12]);
            code = block_move(false, wram(self.rng), to, 1 + u16::from(to < end || !self.m8), widths);
        }
        self.emit(&code);
        // DB at $7F, and X and Y small; LDA #.
        self.emit(&[0xF4, 0x7F, 0x7F, 0xAB, 0xAB]);
        self.emit(if self.x8 { &[0xA2, 0x05, 0xA0, 0x09] } else { &[0xA2, 0x05, 0x00, 0xA0, 0x09, 0x00] });
        self.emit(&[0xA9]);
        let v = self.imm_m();
        self.emit(&v);
    }

    /// A jump through a pointer to what follows, or a call: JMP (abs) or JML [abs] of one in
    /// WRAM, which may cross a page, or in the divider's quotient; JMP (abs,X) or JSR (abs,X)
    /// of a table in the code; or JSR (abs,X) of its own return address, on the stack.
    fn pointer_jump(&mut self) {
        let word = |a: u32| [a as u8, (a >> 8) as u8];
        // LDA of 16 bits, STA long.
        let set = |v: u32, to: u32| [&[0xA9][..], &word(v), &[0x8F], &word(to), &[0x00]].concat();
        let ldx = |x8: bool, v: u32| if x8 { vec![0xA2, v as u8] } else { [&[0xA2][..], &word(v)].concat() };
        let at = self.origin + self.code.len() as u32;
        // X, of 16 bits now and then with an address that wraps in the bank.
        let (small, pick) = (self.rng.below(0x40) as u32, self.rng.below(4) as u32);
        let index = if !self.x8 && self.rng.below(3) == 0 { 0xFF80 + small } else { small };
        match self.rng.below(6) {
            0 | 1 => {
                // REP #$20 / the pointer to what follows, in two words / SEP #$20, if A has 8
                // bits / JMP (abs) or JML [abs]
                let (long, p) = (self.rng.below(2) == 0, self.rng.pick(&[0x1F10u32, 0x0FFE, 0x0FFF]));
                let next = at + 2 + 14 + if self.m8 { 2 } else { 0 } + 3;
                self.emit(&[&[0xC2, 0x20][..], &set(next, p), &set(next >> 16, p + 2)].concat());
                self.emit(if self.m8 { &[0xE2, 0x20] } else { &[] });
                self.emit(&[&[if long { 0xDC } else { 0x6C }][..], &word(p)].concat());
            }
            2 => {
                // REP #$20 / the address of what follows, to divide / SEP #$20 / LDA #1 /
                // STA $004206 / NOPs until it is done / REP #$20, if A has 16 bits / JMP ($4214)
                let next = at + 2 + 7 + 2 + 2 + 4 + 9 + if self.m8 { 0 } else { 2 } + 3;
                self.emit(&[&[0xC2, 0x20][..], &set(next, 0x4204), &[0xE2, 0x20, 0xA9, 1]].concat());
                self.emit(&[0x8F, 0x06, 0x42, 0x00]);
                self.emit(&[0xEA; 9]);
                self.emit(if self.m8 { &[] } else { &[0xC2, 0x20] });
                self.emit(&[0x6C, 0x14, 0x42]);
            }
            3 | 4 => {
                // LDX # / JMP (abs,X) over the table, to one of the NOPs after it
                let load = ldx(self.x8, index + 2 * pick);
                let table = at + load.len() as u32 + 3;
                self.emit(&[&load[..], &[0x7C], &word(table.wrapping_sub(index))].concat());
                self.emit(&(0..4).flat_map(|i| word(table + 8 + i)).collect::<Vec<_>>());
                self.emit(&[0xEA; 4]);
            }
            _ if self.rng.below(2) == 0 => {
                // LDX # / BRA over the table / JSR (abs,X), to INY; RTS at $9000 or its RTS
                let load = ldx(self.x8, index + 2 * pick);
                let table = at + load.len() as u32 + 2;
                self.emit(&[&load[..], &[0x80, 8], &[0x00, 0x90, 0x01, 0x90].repeat(2)].concat());
                self.emit(&[&[0xFC][..], &word(table.wrapping_sub(index))].concat());
            }
            _ => {
                // LDX # / JSR (abs,X) to its last byte, of an ASL $0500,X / the return address off
                self.emit(&[&ldx(self.x8, small)[..], &[0xFC], &word(0x1EFF - small), &[0x00, 0x05]].concat());
                self.emit(if self.m8 { &[0x68, 0x68] } else { &[0x68] });
            }
        }
        let load = ldx(self.x8, 5);
        self.emit(&load);
    }

    /// A status register pulled: any flags, but decimal mode only now and then, and with 16-bit
    /// index registers now and then with something in their high bytes, which 8 bits lose.
    fn pull_status(&mut self) {
        let p = self.rng.byte() & if self.rng.below(4) == 0 { 0xFF } else { 0xF7 };
        if !self.x8 && self.rng.below(2) == 0 {
            let (x, y) = (self.imm_16(), self.imm_16());
            self.emit(&[&[0xA2][..], &x, &[0xA0], &y].concat());
        }
        // LDA #p / PHA, with 8-bit A for them / PLP
        self.emit(if self.m8 { &[] } else { &[0xE2, 0x20] });
        self.emit(&[0xA9, p, 0x48]);
        self.emit(if self.m8 { &[] } else { &[0xC2, 0x20] });
        self.emit(&[0x28]);
        (self.m8, self.x8) = (p & 0x20 != 0, p & 0x10 != 0);
        // STX and STY of what is left of them, then small ones again.
        self.emit(&[0x86, 0x20, 0x84, 0x22]);
        self.emit(if self.x8 { &[0xA2, 0x05, 0xA0, 0x09] } else { &[0xA2, 0x05, 0x00, 0xA0, 0x09, 0x00] });
    }

    fn imm_16(&mut self) -> [u8; 2] {
        (self.rng.next() as u16).to_le_bytes()
    }

    /// One instruction (or a few that belong together).
    fn insn(&mut self) {
        let r = self.rng.below(111);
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
                    0xB8, 0xD8, 0xEA, 0x78, 0x58,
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
            98..=100 => self.block_move(),
            101..=103 => self.pointer_jump(),
            104..=106 => self.pull_status(),
            _ if self.ram && self.rng.below(2) == 0 => {
                // Code that changes itself: STA into the operand of the LDA # after it, of the
                // accumulator's width.
                let operand = self.origin + self.code.len() as u32 + 5;
                self.emit(&[0x8F, operand as u8, (operand >> 8) as u8, (operand >> 16) as u8, 0xA9]);
                let v = self.imm_m();
                self.emit(&v);
            }
            _ => {
                // An instruction of the interpreter's: SEP #$04, REP #$04 or WDM.
                let op = self.rng.pick(&[0xE2u8, 0xC2, 0x42]);
                self.emit(&[op, 0x04]);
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
    program_after(seed, ram, &[], 0x00, &[])
}

/// Where the data of [`program_after`] is, in ROM and in the S-CPU's space.
const DATA_IN_ROM: usize = 0x3000;
const DATA: u16 = 0x8000 + DATA_IN_ROM as u16;

/// [`program`] that first runs the code `setup`, which leaves the registers as it finds them
/// and goes on in bank `bank`, with `data` at [`DATA`].
fn program_after(seed: u64, ram: bool, setup: &[u8], bank: u8, data: &[u8]) -> Cartridge {
    let mut rng = Rng(seed | 1);
    let in_rom = u32::from_be_bytes([0, bank, 0x80, 0x00]) + (PRELUDE.len() + setup.len()) as u32;
    let origin = if ram { RAM_ORIGIN } else { in_rom };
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
    code.extend_from_slice(setup);
    assert!(code.len() + if ram { 0 } else { body.len() } < 0x1000, "the subroutines' place");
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
    rom[DATA_IN_ROM..DATA_IN_ROM + data.len()].copy_from_slice(data);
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
    let programs: Vec<(u64, bool)> = (1..=130).flat_map(|seed| [(seed, false), (seed, true)]).collect();
    let stats = ok_test::each(&programs, |&(seed, ram)| {
        let cart = program(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), ram);
        let mut interp = Snes::new(&cart, None).unwrap();
        let mut jitted = Snes::new(&cart, None).unwrap();
        // Half of them have their code compiled once it has run a few times, as games do.
        let mut jit = Jit::new(JitConfig { eager: seed % 2 == 0, ..LINKED }).unwrap();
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
        jit.stats()
    });
    let compiled: u64 = stats.iter().map(|s| s.dispatches).sum();
    let modified: u64 = stats.iter().map(|s| s.self_modified).sum();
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
    let programs: Vec<(u64, bool)> = (1..=20).flat_map(|seed| [(seed, false), (seed, true)]).collect();
    ok_test::each(&programs, |&(seed, ram)| {
        let cart = program(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), ram);
        let mut interp = Snes::new(&cart, None).unwrap();
        let mut jitted = Snes::new(&cart, None).unwrap();
        let mut jit = Jit::new(UNLINKED).unwrap();
        for frame in 0..4 {
            if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
                panic!("seed {seed} (in RAM: {ram}), frame {frame}: {detail}");
            }
        }
        assert!(interp.save_state() == jitted.save_state(), "seed {seed}: the consoles differ after their frames");
        assert_eq!(jit.stats().links, 0);
    });
}

/// Code for a setup of [`program_after`] that has the four channels do HDMA in most lines, with
/// random transfers and random tables, direct and indirect, and the data with these: in ROM, and
/// copied to WRAM, over the program's variables too, which its stores change as HDMA reads them;
/// some cross pages of 4 KiB. Now and then a channel reads the B-bus, or writes WRAM's port or
/// SETINI. With `fast`, it sets MEMSEL and goes on in bank $80.
fn hdma_setup(rng: &mut Rng, fast: bool) -> (Vec<u8>, Vec<u8>) {
    let (mut code, mut data) = (Vec::new(), Vec::new());
    let poke = |addr: u16, v: u8| [0xA9, v, 0x8F, addr as u8, (addr >> 8) as u8, 0x00];
    // The tables are $400 bytes apart, and those in WRAM lie as they do in ROM.
    let mut pokes = Vec::new();
    for ch in 0..4u16 {
        let indirect = rng.below(2) == 0;
        let to_a = rng.below(12) == 0;
        let params = rng.below(6) as u8 | u8::from(indirect) << 6 | u8::from(to_a) << 7;
        let port = rng.pick(&[0x00, 0x05, 0x0D, 0x21, 0x22, 0x26, 0x2C, 0x32, 0x32, 0x40, 0x33, 0x80]);
        let unit = [1, 2, 2, 4, 4, 4][usize::from(params & 7)];
        let from = DATA + data.len() as u16;
        // At $00:0240, among the direct page's variables; at $7F:0E00, among those of the data
        // bank; at $7E:5E00.
        let (bank, table) = rng.pick(&[(0x00, from), (0x00, from), (0x00, 0x0240), (0x7F, 0x0E00), (0x7E, 0x5E00)]);
        let table = if table == from { from } else { table + ch * 0x20 };
        if table != from {
            // LDX #from / LDY #table / LDA #$03FF / MVN bank,$00 / PEA $7F7F / PLB / PLB
            let ([a, b], [c, d]) = (from.to_le_bytes(), table.to_le_bytes());
            code.extend_from_slice(&[0xA2, a, b, 0xA0, c, d, 0xA9, 0xFF, 0x03, 0x54, bank, 0x00]);
            code.extend_from_slice(&[0xF4, 0x7F, 0x7F, 0xAB, 0xAB]);
        }
        let (mut lines, end) = (0, data.len() + 0x400);
        while lines < 224 && end - data.len() > 0x100 {
            // Up to 40 lines, with a transfer in each or in the first alone.
            let (n, each) = (1 + rng.below(40) as u8, rng.below(4) != 0);
            data.push(n | u8::from(each) << 7);
            lines += u32::from(n);
            if indirect {
                data.extend_from_slice(&(rng.next() as u16 & 0x1FFF).to_le_bytes());
            } else {
                data.extend((0..unit * if each { usize::from(n) } else { 1 }).map(|_| rng.byte()));
            }
        }
        data.resize(end, 0);
        let [lo, hi] = table.to_le_bytes();
        let regs = [params, port, lo, hi, bank, 0, 0, rng.pick(&[0x7E, 0x7F])];
        pokes.extend((0..8).filter(|r| !(5..7).contains(r)).map(|r| (0x4300 + ch * 0x10 + r, regs[usize::from(r)])));
    }
    code.extend_from_slice(&[0xE2, 0x20]);
    for (addr, v) in pokes {
        code.extend_from_slice(&poke(addr, v));
    }
    code.extend_from_slice(&poke(0x420C, 1 + rng.below(15) as u8));
    code.extend_from_slice(&poke(0x420D, u8::from(fast)));
    code.extend_from_slice(&[0xC2, 0x20]);
    if fast {
        let next = 0x8000 + (PRELUDE.len() + code.len()) as u16 + 4;
        code.extend_from_slice(&[0x5C, next as u8, (next >> 8) as u8, 0x80]);
    }
    (code, data)
}

/// Compiled code runs the instructions that the HDMA of a line comes in: with whatever cycles
/// they take and whatever they write, it comes in them as in the interpreter's.
#[test]
fn random_programs_run_alike_with_hdma_in_their_lines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let setups: Vec<(u64, bool)> = (1..=40).flat_map(|seed| [false, true].map(|ram| (seed, ram))).collect();
    ok_test::each(&setups, |&(seed, ram)| {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let fast = seed % 2 == 0;
        let (setup, data) = hdma_setup(&mut rng, fast);
        let cart = program_after(rng.next(), ram, &setup, if fast { 0x80 } else { 0x00 }, &data);
        let new = || Snes::new(&cart, None).unwrap();
        let at = format!("seed {seed} (in RAM: {ram})");
        let (mut interp, mut jitted, mut jit) = (new(), new(), Jit::new(LINKED).unwrap());
        for frame in 0..6 {
            interp.run_frame();
            jit.run_frame(&mut jitted);
            assert!(interp.save_state() == jitted.save_state(), "{at}, frame {frame}: the consoles differ");
        }
        // Block by block.
        let (mut interp, mut jitted, mut jit) = (new(), new(), Jit::new(UNLINKED).unwrap());
        for frame in 0..3 {
            if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
                panic!("{at}, frame {frame}: {detail}");
            }
        }
        assert!(interp.save_state() == jitted.save_state(), "{at}: the consoles differ after their frames");
    });
}

/// PHP, `v` into the register at `addr`, PLP: whatever the widths, which stay.
fn poke(addr: u16, v: u8) -> [u8; 12] {
    let [lo, hi] = addr.to_le_bytes();
    // PHP / SEP #$20 / PHA / LDA #v / STA $00addr / PLA / PLP
    [0x08, 0xE2, 0x20, 0x48, 0xA9, v, 0x8F, lo, hi, 0x00, 0x68, 0x28]
}

/// An access of the register at `reg`, a write or a read whose value (or the flags it leaves)
/// goes to WRAM, for a program with DB at a system bank `bank` and D at `d`: 8 or 16 bits, as
/// the widths are, in any mode that reaches it, or in some through a pointer at $10 if D is 0.
fn access_register(rng: &mut Rng, reg: u16, write: bool, (m8, x8): (bool, bool), bank: u8, d: u16) -> Vec<u8> {
    let abs = |op: u8, a: u16| vec![op, a as u8, (a >> 8) as u8];
    // LDA, LDX or LDY of a value.
    let load = |op: u8, v: u16, w8: bool| if w8 { vec![op, v as u8] } else { abs(op, v) };
    let keep = 0x0800 + rng.below(0x400) as u16;
    let (value, index) = (rng.next() as u16, rng.below(3) as u16);
    // PHP / SEP #$20 / PLA / STA keep / REP #$20, if A has 16 bits.
    let flags = [vec![0x08, 0xE2, 0x20, 0x68], abs(0x8D, keep), if m8 { vec![] } else { vec![0xC2, 0x20] }].concat();
    let direct = reg.wrapping_sub(d);
    if rng.below(4) == 0 {
        // The instructions but the accumulator's, in the direct page or not.
        let (op, before, after) = match (write, rng.below(3)) {
            (true, 0) => (0x86, load(0xA2, value, x8), vec![]),       // STX
            (true, 1) => (0x84, load(0xA0, value, x8), vec![]),       // STY
            (true, _) => (0x64, vec![], vec![]),                      // STZ
            (_, 0) => (0xA6, vec![], abs(0x8E, keep)),                // LDX / STX
            (_, 1) => (0xA4, vec![], abs(0x8C, keep)),                // LDY / STY
            (_, _) => (rng.pick(&[0x24, 0xE4, 0xC4]), vec![], flags), // BIT, CPX, CPY
        };
        let access = match op {
            _ if direct < 0x100 => vec![op, direct as u8],
            0x64 => abs(0x9C, reg),
            _ => abs(op | 0x08, reg),
        };
        return [before, access, after].concat();
    }
    // STA, or LDA, CMP, AND, ORA and ADC, then STA.
    let op = if write { 0x80 } else { rng.pick(&[0xA0u8, 0xA0, 0xC0, 0x20, 0x00, 0x60]) };
    let mut code = if write { load(0xA9, value, m8) } else { vec![] };
    let mode = rng.below(if d == 0 { 8 } else { 5 });
    if mode >= 5 {
        // PHP / REP #$20 / LDA #reg / STA $10 / LDA #bank / STA $12 / PLP / LDA #value
        code =
            [&[0x08, 0xC2, 0x20][..], &abs(0xA9, reg), &[0x85, 0x10, 0xA9, bank, 0, 0x85, 0x12, 0x28], &code].concat();
    }
    code.extend(match mode {
        0 if direct < 0x100 => vec![op | 0x05, direct as u8],
        0 | 1 => abs(op | 0x0D, reg),
        2 => [load(0xA2, index, x8), abs(op | 0x1D, reg - index)].concat(),
        3 => [load(0xA0, index, x8), abs(op | 0x19, reg - index)].concat(),
        4 => [abs(op | 0x0F, reg), vec![bank]].concat(),
        5 => vec![op | 0x12, 0x10],
        6 => [load(0xA0, 0, x8), vec![op | 0x11, 0x10]].concat(),
        _ => vec![op | 0x07, 0x10],
    });
    if !write {
        code.extend(abs(0x8D, keep));
    }
    code
}

/// A LoROM cartridge whose program moves blocks, over and over: up in WRAM over the byte
/// before, which fills it, down from ROM to WRAM, and from the PPU's registers.
fn moves_program() -> Cartridge {
    let widths = (false, false);
    let code = [
        &[0x78, 0x18, 0xFB, 0xC2, 0x30][..], // SEI / CLC / XCE / REP #$30
        &block_move(false, 0x7E_2000, 0x7E_2001, 0x1000, widths),
        &block_move(true, 0x00_9FFF, 0x7F_4FFF, 0x1000, widths),
        &block_move(false, 0x00_2134, 0x7E_4000, 0x40, widths),
        &[0x4C, 0x03, 0x80], // JMP $8003
    ]
    .concat();
    let mut rng = Rng(1);
    small_program(&code, (0..0x2_0000).map(|_| rng.byte()).collect())
}

/// A LoROM cartridge of the image `rom` with `code` at its start, where reset goes.
fn small_program(code: &[u8], mut rom: Vec<u8>) -> Cartridge {
    rom[..code.len()].copy_from_slice(code);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT SMALL      ");
    rom[h + 0x15..h + 0x1C].copy_from_slice(&[0x20, 0, 0x07, 0, 0, 0, 0]);
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

/// `cart`'s program runs alike on both engines, in compiled code but for the few instructions
/// that come at an event.
fn assert_runs_compiled(cart: &Cartridge) {
    let new = || Snes::new(cart, None).unwrap();
    let (mut interp, mut jitted, mut jit) = (new(), new(), Jit::new(LINKED).unwrap());
    let frames = 6;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
    }
    let s = jit.stats();
    assert!(s.interpreted < 10 * frames, "{} instructions interpreted in {frames} frames", s.interpreted);
}

/// Code in WRAM that changes before each run goes to the interpreter in the end, but not the code
/// in ROM that jumps to it.
#[test]
fn code_that_goes_on_in_changed_code_stays_compiled() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xE2, 0x30, // SEI / CLC / XCE / SEP #$30
        0xA9, 0xA9, 0x8D, 0x00, 0x02, 0xA9, 0x60, 0x8D, 0x02, 0x02, // LDA # / RTS to $0200
        0xEE, 0x01, 0x02, 0x20, 0x00, 0x02, 0x80, 0xF8, // $800F: INC $0201 / JSR $0200 / BRA $800F
    ];
    let mut snes = Snes::new(&small_program(&code, vec![0; 0x2_0000]), None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for _ in 0..4 {
        jit.run_frame(&mut snes);
    }
    let dispatched = |pc| jit.block_info(&snes, pc).map(|b| b.dispatched);
    assert_eq!(dispatched(0x0200), Some(Dispatched::Interpreter));
    for pc in [0x800F, 0x8015] {
        assert_eq!(dispatched(pc), Some(Dispatched::Compiled), "${pc:04X}");
    }
}

/// Code is compiled once it has run a few times: what runs once stays the interpreter's, and
/// loops are compiled.
#[test]
fn code_that_runs_once_is_not_compiled() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xE2, 0x30, // SEI / CLC / XCE / SEP #$30
        0xE6, 0x10, 0xA2, 0x00, // $8005: INC $10 / LDX #$00
        0xE6, 0x12, 0xCA, 0xD0, 0xFB, // $8009: INC $12 / DEX / BNE $8009
        0xE6, 0x14, 0x80, 0xFC, // $800E: INC $14 / BRA $800E
    ];
    let new = || Snes::new(&small_program(&code, vec![0; 0x2_0000]), None).unwrap();
    for (eager, once) in [(false, Dispatched::Nothing), (true, Dispatched::Compiled)] {
        let (mut interp, mut jitted) = (new(), new());
        let mut jit = Jit::new(JitConfig { eager, ..LINKED }).unwrap();
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "eager: {eager}: the consoles differ");
        let dispatched = |pc| jit.block_info(&jitted, pc).map(|b| b.dispatched);
        assert_eq!(dispatched(0x8003), Some(once), "eager: {eager}");
        for pc in [0x8009, 0x800E] {
            assert_eq!(dispatched(pc), Some(Dispatched::Compiled), "eager: {eager}, ${pc:04X}");
        }
    }
}

/// Code that has only run on from what comes before it is new where a jump leads to it.
#[test]
fn new_code_is_the_interpreter_s_up_to_a_jump() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xE2, 0x30, // SEI / CLC / XCE / SEP #$30
        0x20, 0x16, 0x80, 0x20, 0x16, 0x80, 0x20, 0x16, 0x80, 0x20, 0x16, 0x80, // JSR $8016 four times
        0x20, 0x18, 0x80, 0x80, 0xFE, // JSR $8018 / BRA to itself
        0xE6, 0x10, 0xE6, 0x12, 0x60, // $8016: INC $10 / $8018: INC $12 / RTS
    ];
    let new = || Snes::new(&small_program(&code, vec![0; 0x2_0000]), None).unwrap();
    for (eager, found) in [(false, Dispatched::Nothing), (true, Dispatched::Compiled)] {
        let (mut interp, mut jitted) = (new(), new());
        let mut jit = Jit::new(JitConfig { eager, ..LINKED }).unwrap();
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "eager: {eager}: the consoles differ");
        for pc in [0x8016, 0x8018] {
            assert_eq!(jit.block_info(&jitted, pc).map(|b| b.dispatched), Some(found), "eager: {eager}, ${pc:04X}");
        }
    }
}

/// Where an event stops a run inside a long block, the interpreter does not run the rest of it.
#[test]
fn a_block_goes_on_where_an_event_stopped_it() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    // SEI / CLC / XCE / SEP #$30, and $8005: INC $10 300 times / JMP $8005
    let mut code = vec![0x78, 0x18, 0xFB, 0xE2, 0x30];
    code.extend([0xE6, 0x10].repeat(300));
    code.extend([0x4C, 0x05, 0x80]);
    let mut snes = Snes::new(&small_program(&code, vec![0; 0x2_0000]), None).unwrap();
    let mut jit = Jit::new(JitConfig { eager: false, ..LINKED }).unwrap();
    for _ in 0..4 {
        jit.run_frame(&mut snes);
    }
    let warm = jit.stats();
    for _ in 0..16 {
        jit.run_frame(&mut snes);
    }
    let s = jit.stats() - warm;
    assert!(s.interpreted < 2000, "{} instructions interpreted in 16 frames", s.interpreted);
}

/// Accesses of the registers do not fault first, at addresses that are known as their code is
/// compiled; one through the data bank does that the block itself has just loaded.
#[test]
fn accesses_of_the_registers_do_not_fault_first() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = |load: u8| [
        0x78, 0x18, 0xFB, 0xE2, 0x30, // SEI / CLC / XCE / SEP #$30
        0xF4, 0x00, 0x21, 0x2B, 0x80, 0x00, // PEA $2100 / PLD / BRA to the next
        0xAD, 0x40, 0x21, 0x85, 0x10, // $800B: LDA $2140 / STA $10, of the direct page at $2100
        0x8F, 0x22, 0x21, 0x00, 0x9C, 0x22, 0x21, // STA $002122 / STZ $2122
        0x4B, load, 0xAD, 0x3F, 0x21, // PHK / PLB or PLA / LDA $213F
        0x80, 0xEB, // BRA $800B
    ];
    for (load, faults) in [(0x68, 0), (0xAB, 1)] {
        let new = || Snes::new(&small_program(&code(load), vec![0; 0x2_0000]), None).unwrap();
        let (mut interp, mut jitted, mut jit) = (new(), new(), Jit::new(LINKED).unwrap());
        for frame in 0..4 {
            interp.run_frame();
            jit.run_frame(&mut jitted);
            assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
        }
        let s = jit.stats();
        assert_eq!(s.fastmem_faults, faults, "{s:?}");
        assert!(s.interpreted < 40, "{} instructions interpreted", s.interpreted);
    }
}

/// Compiled code moves blocks, an instruction for each byte, wherever they are.
#[test]
fn block_moves_run_compiled() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    assert_runs_compiled(&moves_program());
}

/// Compiled code goes on after a return or a jump through a pointer without the dispatcher, in the
/// widths that A, X and Y have then, and after all the code was dropped, in the code compiled
/// since.
#[test]
fn returns_go_on_in_compiled_code() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xC2, 0x30, 0xA2, 0xFF, 0x1F, 0x9A, // SEI / CLC / XCE / REP #$30 / S = $1FFF
        0xE2, 0x20, 0x20, 0x28, 0x80, // $8009: SEP #$20 / JSR $8028
        0x22, 0x2B, 0x80, 0x00, // JSL $00802B
        0xC2, 0x20, 0x20, 0x28, 0x80, 0x20, 0x28, 0x80, // REP #$20 / JSR $8028 / JSR $8028
        0xA2, 0x02, 0x00, 0xFC, 0x2E, 0x80, // LDX #2 / JSR ($802E,X)
        0xF4, 0x23, 0x80, 0x60, // PEA $8023 / RTS
        0xEA, 0x7C, 0x30, 0x80, // $8024: NOP / JMP ($8030,X)
        0xE6, 0x10, 0x60, // $8028: INC $10 / RTS
        0xE6, 0x12, 0x6B, // $802B: INC $12 / RTL
        0x00, 0x00, 0x28, 0x80, 0x09, 0x80, // $802E
    ];
    let new = || Snes::new(&small_program(&code, vec![0; 0x2_0000]), None).unwrap();
    let (mut interp, mut jitted, mut jit) = (new(), new(), Jit::new(LINKED).unwrap());
    let frames = 6;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
        if frame % 2 == 0 {
            jit.flush();
        }
    }
    let s = jit.stats();
    assert!(s.dispatches < 40 * frames, "compiled code was entered {} times in {frames} frames", s.dispatches);
}

/// Code in WRAM that a return leads to, changed now and then, is compiled anew each time, not
/// at each return.
#[test]
fn returns_go_on_in_the_code_as_it_is_now() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xE2, 0x30, // SEI / CLC / XCE / SEP #$30
        0x9C, 0x01, 0x02, 0xA9, 0xA9, 0x8D, 0x00, 0x02, // LDA #0 / JMP $801C to $0200
        0xA9, 0x4C, 0x8D, 0x02, 0x02, 0xA9, 0x1C, 0x8D, 0x03, 0x02, 0xA9, 0x80, 0x8D, 0x04, 0x02,
        0x85, 0x12, 0xE6, 0x10, 0xD0, 0x03, // $801C: STA $12 / INC $10 / BNE to PEA
        0xEE, 0x01, 0x02, // INC $0201
        0xF4, 0xFF, 0x01, 0x60, // PEA $01FF / RTS
    ];
    let new = || Snes::new(&small_program(&code, vec![0; 0x2_0000]), None).unwrap();
    let (mut interp, mut jitted, mut jit) = (new(), new(), Jit::new(LINKED).unwrap());
    interp.run_frame();
    jit.run_frame(&mut jitted);
    assert!(interp.save_state() == jitted.save_state(), "the consoles differ");
    let changes = jitted.bus.peek(0x7E_0201).into();
    assert!((3..16).contains(&changes), "the code changed {changes} times");
    assert_eq!(jit.stats().self_modified, changes);
}

/// Compiled code masks IRQs and lets them come.
#[test]
fn sei_and_cli_run_compiled() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xE2, 0x30, // SEI / CLC / XCE / SEP #$30
        0x58, 0x08, 0xE6, 0x10, 0x78, 0x08, 0xE6, 0x12, // $8005: CLI / PHP / INC $10 / SEI / PHP / INC $12
        0x68, 0x85, 0x14, 0x68, 0x85, 0x16, 0x80, 0xF0, // PLA / STA $14 / PLA / STA $16 / BRA $8005
    ];
    assert_runs_compiled(&small_program(&code, vec![0; 0x2_0000]));
}

/// Compiled code goes on after a PLP, in the widths it pulls, whichever they are.
#[test]
fn routines_that_keep_the_flags_run_compiled() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xC2, 0x30, // SEI / CLC / XCE / REP #$30
        0x20, 0x1E, 0x80, // $8005: JSR $801E
        0xE2, 0x20, 0x20, 0x1E, 0x80, // SEP #$20 / JSR $801E
        0xE2, 0x10, 0x20, 0x1E, 0x80, // SEP #$10 / JSR $801E
        0xC2, 0x20, 0x20, 0x1E, 0x80, // REP #$20 / JSR $801E
        0xC2, 0x30, 0x80, 0xEA, 0xEA, 0xEA, 0xEA, // REP #$30 / BRA $8005
        0x08, 0xE2, 0x30, 0xE6, 0x10, 0x28, // $801E: PHP / SEP #$30 / INC $10 / PLP
        0xA9, 0xEA, 0xEA, 0xA2, 0xEA, 0xEA, 0x60, // LDA # and LDX # of $EAEA, or of $EA / NOP / RTS
    ];
    assert_runs_compiled(&small_program(&code, vec![0; 0x2_0000]));
}

/// Compiled code jumps and calls through pointers in ROM and WRAM.
#[test]
fn jumps_through_pointers_run_compiled() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xC2, 0x30, // SEI / CLC / XCE / REP #$30
        0xA9, 0x20, 0x80, 0x85, 0x10, 0xA9, 0x00, 0x00, 0x85, 0x12, // $00:8020 to $10-$13
        0xA2, 0x02, 0x00, 0x7C, 0x40, 0x80, // $800F: LDX #2 / JMP ($8040,X)
        0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA,
        0xFC, 0x44, 0x80, // $8020: JSR ($8044,X)
        0xDC, 0x48, 0x80, // JML [$8048]
        0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA,
        0x1A, 0x60, // $8030: INC A / RTS
        0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA,
        0x00, 0x00, 0x4B, 0x80, // $8040
        0x00, 0x00, 0x30, 0x80, // $8044
        0x0F, 0x80, 0x00, // $8048
        0x6C, 0x10, 0x00, // $804B: JMP ($0010)
    ];
    assert_runs_compiled(&small_program(&code, vec![0; 0x2_0000]));
}

/// Code that a block goes through with a REP before it is entered with 8-bit A too.
#[test]
fn code_runs_in_the_widths_it_is_entered_with() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xE2, 0x30, // SEI / CLC / XCE / SEP #$30
        0x20, 0x0D, 0x80, 0x20, 0x0F, 0x80, 0x80, 0xF8, // $8005: JSR $800D / JSR $800F / BRA $8005
        0xC2, 0x20, // $800D: REP #$20
        0xA9, 0xEA, 0xEA, // $800F: LDA #$EAEA, or LDA #$EA / NOP
        0x85, 0x10, 0xE2, 0x30, 0x60, // STA $10 / SEP #$30 / RTS
    ];
    assert_runs_compiled(&small_program(&code, vec![0; 0x2_0000]));
}

/// Compiled code goes on through REP and SEP while the divider runs, when no block of it would
/// be entered.
#[test]
fn divisions_run_compiled_as_the_widths_change() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    #[rustfmt::skip]
    let code = [
        0x78, 0x18, 0xFB, 0xC2, 0x30, // SEI / CLC / XCE / REP #$30
        0xA9, 0x34, 0x12, 0x8D, 0x04, 0x42, // LDA #$1234 / STA $4204
        0xE2, 0x20, 0xA9, 0x07, 0x8D, 0x06, 0x42, // SEP #$20 / LDA #$07 / STA $4206
        0xC2, 0x20, 0xEB, 0xEB, 0xEA, // REP #$20 / XBA / XBA / NOP
        0xA9, 0x80, 0x00, 0x38, 0xED, 0x14, 0x42, 0x85, 0x10, // LDA #$0080 / SEC / SBC $4214 / STA $10
        0x4C, 0x05, 0x80, // JMP $8005
    ];
    assert_runs_compiled(&small_program(&code, vec![0; 0x2_0000]));
}

/// A LoROM cartridge whose program, from seed `seed`, reads and writes registers in random
/// instructions ([`access_register`]), over and over: the PPU's, the S-SMP's and WRAM's ports,
/// the S-CPU's own, its DMA's, and open bus, with the direct page at some of them for some
/// seeds. NMIs and the timer's IRQs come as its writes of $4200-$420A have them, counted at
/// $7E:1FE0 and $7E:1FE1, the HDMA of four channels as those of $420C do, and DMA of some
/// bytes.
fn registers_program(seed: u64) -> Cartridge {
    let mut rng = Rng(seed | 1);
    let mut rom = vec![0u8; 0x2_0000];
    rom[0x4000..0x7F00].fill_with(|| rng.byte());
    let d = rng.pick(&[0x0000u16, 0x0000, 0x2100, 0x2118, 0x4200]);
    let bank = rng.pick(&[0x00, 0x80]);
    // SEI / CLC / XCE / REP #$30 / LDX #$1F00 / TXS / DB and D by the stack
    let mut code = vec![0x78, 0x18, 0xFB, 0xC2, 0x30, 0xA2, 0x00, 0x1F, 0x9A];
    code.extend_from_slice(&[0xF4, bank, bank, 0xAB, 0xAB, 0xF4, d as u8, (d >> 8) as u8, 0x2B]);
    // Channels 4-7 do HDMA from ROM; WRAM's port is in bank $7F.
    for ch in 4..8 {
        let port = rng.pick(&[0x00, 0x05, 0x0D, 0x21, 0x22, 0x32, 0x40, 0x80]);
        for (r, v) in [rng.byte() & 0x47, port, 0, 0xC0 + rng.byte() % 0x3F, 0, 0, 0, 0].into_iter().enumerate() {
            code.extend(poke(0x4300 + ch * 0x10 + r as u16, v));
        }
    }
    code.extend(poke(0x2183, 1));
    code.push(rng.pick(&[0x58, 0x78])); // CLI or SEI
    // JML to the next instruction in the bank, whose ROM MEMSEL makes faster if it is $80.
    let start = 0x8000 + code.len() as u16 + 4;
    code.extend_from_slice(&[0x5C, start as u8, (start >> 8) as u8, bank]);
    code.extend_from_slice(&[0xC2, 0x30]);
    let (mut m8, mut x8) = (false, false);
    for _ in 0..100 {
        match rng.below(26) {
            0..=2 => {
                let (v, set) = (rng.pick(&[0x20u8, 0x10, 0x30]), rng.below(3) != 0);
                code.extend_from_slice(&[if set { 0xE2 } else { 0xC2 }, v]);
                m8 = if v & 0x20 != 0 { set } else { m8 };
                x8 = if v & 0x10 != 0 { set } else { x8 };
            }
            // Time without an access: NOP, XBA, INC A, CLC.
            3..=5 => code.extend((0..1 + rng.below(6)).map(|_| rng.pick(&[0xEAu8, 0xEB, 0x1A, 0x18]))),
            // A return to what follows it: PER / RTS.
            6 => code.extend_from_slice(&[0x62, 0x00, 0x00, 0x60]),
            7 => code.extend(poke(0x420C, rng.byte() & rng.pick(&[0x00, 0xF0]))),
            8 => code.extend(poke(0x4200, rng.byte() & 0xB1)),
            9 => {
                // DMA of up to 32 bytes of ROM.
                let port = rng.pick(&[0x18, 0x22, 0x04, 0x80, 0x26]);
                let regs = [rng.byte() & 7, port, rng.byte(), 0xC0, 0, 1 + rng.byte() % 32, 0];
                for (r, v) in regs.into_iter().enumerate() {
                    code.extend(poke(0x4300 + r as u16, v));
                }
                if rng.below(2) == 0 {
                    code.extend(poke(0x420B, 1));
                } else {
                    // A block move starts it: of the 1 poked at $0B00.
                    code.extend(poke(0x0B00, 1));
                    let to = u32::from(bank) << 16 | 0x420B;
                    code.extend_from_slice(&[0xC2, 0x10]);
                    code.extend(block_move(false, 0x7E_0B00, to, 1, (m8, false)));
                    code.extend_from_slice(if x8 { &[0xE2, 0x10] } else { &[] });
                }
            }
            10 | 11 => {
                // A block move from registers, or to them, or in WRAM. PEA / PLB / PLB
                let (down, wram) = (rng.below(4) == 0, 0x7E_0900 + rng.below(0x100) as u32);
                let regs = [0x2100 + rng.below(0x31), 0x2134 + rng.below(8), 0x4200 + rng.below(9), 0x4310];
                let reg = u32::from(bank) << 16 | rng.pick(&regs) as u32;
                let (from, to, n) = match rng.below(3) {
                    0 => (reg, wram, 1 + rng.below(3)),
                    1 => (wram, reg, 1 + rng.below(3)),
                    _ => (wram, wram + 0x200, 1 + rng.below(60)),
                };
                code.extend(block_move(down, from, to, n as u16, (m8, x8)));
                code.extend_from_slice(&[0xF4, bank, bank, 0xAB, 0xAB]);
            }
            n => {
                let write = n >= 19;
                let ppu = if write { 0x2100 + rng.below(0x34) } else { 0x2134 + rng.below(12) } as u16;
                let cpu = if write { 0x4200 + rng.below(11) } else { 0x4210 + rng.below(16) } as u16;
                let other = rng.pick(if write {
                    &[0x2118, 0x2119, 0x2140, 0x2141, 0x2142, 0x2143, 0x2180, 0x4016, 0x420D, 0x5000][..]
                } else {
                    &[0x2050, 0x2140, 0x2141, 0x2142, 0x2143, 0x2180, 0x4016, 0x4017, 0x420C, 0x4344][..]
                });
                let reg = rng.pick(&[ppu, cpu, other]);
                code.extend(access_register(&mut rng, reg, write, (m8, x8), bank, d));
            }
        }
    }
    code.extend_from_slice(&[0x4C, start as u8, (start >> 8) as u8]);
    assert!(code.len() < 0x3000, "{} bytes", code.len());
    rom[..code.len()].copy_from_slice(&code);
    // REP #$20 / PHA / SEP #$20 / LDA $004210 or $004211 / LDA count / INC A / STA count /
    // REP #$20 / PLA / RTI
    for (at, flag, count) in [(0x3000, 0x10, 0xE0), (0x3100, 0x11, 0xE1)] {
        let read = [0xC2, 0x20, 0x48, 0xE2, 0x20, 0xAF, flag, 0x42, 0x00];
        let counts = [0xAF, count, 0x1F, 0x7E, 0x1A, 0x8F, count, 0x1F, 0x7E, 0xC2, 0x20, 0x68, 0x40];
        rom[at..at + 22].copy_from_slice(&[&read[..], &counts].concat());
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT REGISTERS  ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2A..h + 0x2C].copy_from_slice(&0xB000u16.to_le_bytes());
    rom[h + 0x2E..h + 0x30].copy_from_slice(&0xB100u16.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

/// Compiled code reads and writes the registers as the interpreter does: at the same master
/// cycles, with the events, the DMA and the interrupts that come around the accesses or of
/// them.
#[test]
fn random_programs_that_reach_the_registers_run_alike() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let seeds: Vec<u64> = (1..=40).collect();
    let interrupts = ok_test::each(&seeds, |&seed| {
        let cart = registers_program(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let new = || Snes::new(&cart, None).unwrap();
        let (mut interp, mut jitted, mut jit) = (new(), new(), Jit::new(LINKED).unwrap());
        for frame in 0..4 {
            interp.run_frame();
            jit.run_frame(&mut jitted);
            assert!(interp.save_state() == jitted.save_state(), "seed {seed}, frame {frame}: the consoles differ");
        }
        let count = |a| u64::from(jitted.bus.peek(a).wrapping_sub(oksfc_core::arena::WRAM_POWER_ON));
        let interrupts = (count(0x7E_1FE0), count(0x7E_1FE1));
        // Block by block.
        let (mut interp, mut jitted, mut jit) = (new(), new(), Jit::new(UNLINKED).unwrap());
        for frame in 0..2 {
            if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
                panic!("seed {seed}, frame {frame}: {detail}");
            }
        }
        assert!(interp.save_state() == jitted.save_state(), "seed {seed}: the consoles differ after their frames");
        // A watch of the registers sees their accesses, at the moments they are made.
        for snes in [&mut interp, &mut jitted] {
            let mut watch = BusWatch::default();
            watch.add(0x2100, 0x43FF, true, true);
            snes.bus.set_watch(Some(watch)).unwrap();
        }
        interp.run_frame();
        jit.run_frame(&mut jitted);
        let hit = |snes: &Snes| snes.bus.watch.as_ref().and_then(|w| w.hit);
        assert!(hit(&interp).is_some() && hit(&interp) == hit(&jitted), "seed {seed}: the watch's hits");
        interrupts
    });
    let (nmis, irqs) = interrupts.iter().fold((0, 0), |(n, i), (nmis, irqs)| (n + nmis, i + irqs));
    assert!(nmis > 40 && irqs > 200, "{nmis} NMIs and {irqs} IRQs");
}

/// A loop that reads the controllers' ports, 16 bits at a time, whose accesses take longer than
/// those of memory: frames end in some of them. NMIs come with `nmi`.
fn controller_program(nmi: bool) -> Cartridge {
    let mut c = Code(Vec::new());
    // Native mode, 16-bit A, the stack at $1F00; NMI on or off.
    let on = u8::from(nmi) << 7;
    c.op(&[0x78, 0x18, 0xFB, 0xC2, 0x30, 0xA2, 0x00, 0x1F, 0x9A, 0xA9, on, 0x00, 0x8D, 0x00, 0x42]);
    let main = c.here();
    // LDA $4016 / BRA main
    c.op(&[0xAD, 0x16, 0x40]);
    c.branch(0x80, main);
    let nmi = c.here();
    c.op(&[0xE6, 0x20, 0x40]); // INC $20 / RTI
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT CONTROLLERS");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2A..h + 0x2C].copy_from_slice(&nmi.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn frames_that_end_in_an_access_of_the_controllers_ports_end_alike() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    for nmi in [true, false] {
        let cart = controller_program(nmi);
        let mut interp = Snes::new(&cart, None).unwrap();
        let mut jitted = Snes::new(&cart, None).unwrap();
        let mut jit = Jit::new(LINKED).unwrap();
        let frames = 120;
        for frame in 0..frames {
            interp.run_frame();
            jit.run_frame(&mut jitted);
            assert!(interp.save_state() == jitted.save_state(), "NMI {nmi}, frame {frame}: the consoles differ");
        }
        let nmis = u64::from(interp.bus.peek(0x20).wrapping_sub(oksfc_core::arena::WRAM_POWER_ON));
        assert_eq!(nmis >= frames - 2, nmi, "{nmis} NMIs");
        // Compiled code makes the accesses, but for some near the events that it may not run
        // through.
        let s = jit.stats();
        assert!(s.interpreted < 20 * frames, "{s:?}");
    }
}

/// A program that multiplies and divides, in random instructions: writes of $4202-$4206 and
/// reads of $4214-$4217 of 8 and 16 bits, at absolute addresses of the data bank $00 (or for a
/// while $7E, WRAM) and at long ones, at random distances from each other in cycles, among
/// instructions of the direct page (D's low byte 0, or not with `odd_d`), changes of D, block
/// moves to the registers and from them, indexed reads that may cross a page, decimal ADC,
/// changes of the widths, branches and calls, while the timer's IRQ comes at each line's dot
/// `htime`, whose handler reads the product. It runs from ROM in bank $00, or with `fast` with
/// MEMSEL set in bank $80. What each read gets goes to WRAM.
fn alu_program(seed: u64, odd_d: bool, fast: bool) -> Cartridge {
    let mut rng = Rng(seed | 1);
    let mut body: Vec<u8> = Vec::new();
    let (mut m8, mut x8) = (false, false);
    // Where the next read's value goes, in WRAM.
    let mut store = 0x0400u16;
    let imm = |rng: &mut Rng, w8: bool| -> Vec<u8> { if w8 { vec![rng.byte()] } else { vec![rng.byte(), rng.byte()] } };
    for _ in 0..160 {
        match rng.below(110) {
            106.. => {
                // PHP / SEI / some cycles, in which an IRQ may come, or else what skips the next
                // instruction every other time: INC $16 / LDA $16 / LSR A / BCS / then STA $4203
                // or $4206 / a few cycles / PLP / LDA of the product or the quotient, kept; or CLI
                // in place of the PLP, which then comes last.
                let nops = |n: u64| vec![0xEA; n as usize];
                let (some, few) = (nops(rng.below(16)), nops(rng.below(9)));
                let (start, result) = rng.pick(&[(0x03u8, 0x16u8), (0x06, 0x14)]);
                body.push(0x08);
                if rng.below(2) == 0 {
                    body.push(0x78);
                    body.extend(some);
                } else {
                    body.extend([0xE6, 0x16, 0xA5, 0x16, 0x4A, 0xB0, 0x03]);
                }
                body.extend([0x8D, start, 0x42]);
                body.extend(few);
                let read = [0xAD, result, 0x42, 0x8D, store as u8, (store >> 8) as u8];
                if rng.below(2) == 0 {
                    body.push(0x28);
                    body.extend(read);
                } else {
                    body.push(0x58);
                    body.extend(read);
                    body.push(0x28);
                }
                store += 2;
            }
            100..=105 => {
                // A block move from WRAM to the registers, whose last byte may start them, then
                // a read; or one from them, right after a write of 8 bits that starts a division.
                let widths = (true, false);
                body.extend([0xE2, 0x20, 0xC2, 0x10]);
                if rng.below(2) == 0 {
                    // Up to $4203 or $4206, or down to them.
                    let (reg, down) = (rng.pick(&[0x4203u32, 0x4206]), rng.below(2) == 0);
                    let n = 1 + rng.below(if down { 1 + u64::from(0x4206 - reg) } else { 2 }) as u16;
                    let to = if down { reg + u32::from(n) - 1 } else { reg + 1 - u32::from(n) };
                    body.extend(block_move(down, 0x7E_0204, to, n, widths));
                    body.extend([0xAD, rng.pick(&[0x14, 0x16]), 0x42, 0x8D, store as u8, (store >> 8) as u8]);
                } else {
                    let mut code = block_move(false, 0x00_4214, 0x7E_0000 | u32::from(store), 4, widths);
                    // STA $4206, right before the move.
                    let at = code.len() - 3;
                    code.splice(at..at, [0x8D, 0x06, 0x42]);
                    body.extend(code);
                    body.extend([0xF4, 0x00, 0x00, 0xAB, 0xAB]);
                }
                store += 4;
                // LDX #3 / LDY #5, and the widths as they were.
                body.extend([0xA2, 0x03, 0x00, 0xA0, 0x05, 0x00]);
                body.extend([0xC2, 0x30, 0xE2, u8::from(m8) << 5 | u8::from(x8) << 4]);
            }
            0..=24 => {
                // A write: a value first, now and then.
                let (op, w8) = rng.pick(&[(0x8Du8, m8), (0x8E, x8), (0x8C, x8), (0x9C, m8), (0x8F, m8)]);
                if rng.below(2) == 0 {
                    let load = match op {
                        0x8E => 0xA2,
                        0x8C => 0xA0,
                        _ => 0xA9,
                    };
                    body.push(load);
                    body.extend(imm(&mut rng, if load == 0xA9 { m8 } else { x8 }));
                }
                let reg = 0x4202 + rng.below(if w8 { 5 } else { 4 }) as u16;
                body.push(op);
                body.extend(reg.to_le_bytes());
                if op == 0x8F {
                    body.push(rng.pick(&[0x00, 0x80]));
                }
            }
            25..=44 => {
                // A read, its value kept.
                let (op, w8, keep) = rng.pick(&[
                    (0xADu8, m8, 0x8Du8),
                    (0x6D, m8, 0x8D),
                    (0x4D, m8, 0x8D),
                    (0xCD, m8, 0x08),
                    (0x2C, m8, 0x08),
                    (0xAF, m8, 0x8D),
                    (0xAE, x8, 0x8E),
                    (0xAC, x8, 0x8C),
                    (0xEC, x8, 0x08),
                ]);
                let reg = 0x4214 + rng.below(if w8 { 4 } else { 3 }) as u16;
                body.push(op);
                body.extend(reg.to_le_bytes());
                if op == 0xAF {
                    body.push(rng.pick(&[0x00, 0x80]));
                }
                if keep == 0x08 {
                    // PHP; PLA: the flags of the comparison.
                    body.extend([0x08, 0x68]);
                    if !m8 {
                        body.extend([0x8D, store as u8, (store >> 8) as u8]);
                    }
                } else {
                    body.extend([keep, store as u8, (store >> 8) as u8]);
                }
                store += 2;
                // Small index registers again, for the indexed reads.
                if keep == 0x8E {
                    body.extend(if x8 { vec![0xA2, 0x03] } else { vec![0xA2, 0x03, 0x00] });
                } else if keep == 0x8C {
                    body.extend(if x8 { vec![0xA0, 0x05] } else { vec![0xA0, 0x05, 0x00] });
                }
            }
            45..=74 => {
                // Cycles that compiled code knows.
                let filler: &[&[u8]] = &[
                    &[0xEA],
                    &[0x18],
                    &[0x78],
                    &[0x58],
                    &[0xEB],
                    &[0xA8],
                    &[0xA5, 0x10],
                    &[0x85, 0x12],
                    &[0xE6, 0x14],
                    &[0xB5, 0x10],
                    &[0xAD, 0x00, 0x01],
                    &[0xAF, 0x00, 0x01, 0x7E],
                    &[0x9D, 0x00, 0x02],
                    &[0x1A],
                ];
                body.extend_from_slice(rng.pick(filler));
            }
            75..=79 => {
                // Indexed reads, which cross a page with X or Y above 7.
                let insn: &[u8] = rng.pick(&[&[0xBDu8, 0xF8, 0x00][..], &[0xB9, 0xF8, 0x00], &[0xB1, 0x20]]);
                body.extend_from_slice(insn);
                let i = rng.below(12) as u8;
                body.extend(if x8 { vec![0xA2, i] } else { vec![0xA2, i, 0x00] });
            }
            80..=81 => body.extend([0x7B, 0x5B]),
            82..=83 => {
                // Decimal ADC of the product.
                body.extend([0xF8, 0x6D, 0x16, 0x42, 0xD8, 0x8D, store as u8, (store >> 8) as u8]);
                store += 2;
            }
            84..=88 => {
                let v = rng.pick(&[0x20u8, 0x10, 0x30]);
                let set = rng.below(2) == 0;
                body.extend([if set { 0xE2 } else { 0xC2 }, v]);
                if v & 0x20 != 0 {
                    m8 = set;
                }
                if v & 0x10 != 0 {
                    x8 = set;
                }
            }
            89..=93 => {
                let op = rng.pick(&[0xD0u8, 0xF0, 0x80, 0x90, 0xB0]);
                body.extend([op, 0x01, 0xEA]);
            }
            94 => body.extend([0x20, 0x00, 0x90]),
            95 => {
                // PER to what follows the RTS / STA $4203 or $4206 / RTS / some cycles / LDA of the
                // product or the quotient, kept.
                let (start, result) = rng.pick(&[(0x03u8, 0x16u8), (0x06, 0x14)]);
                body.extend([0x62, 0x03, 0x00, 0x8D, start, 0x42, 0x60]);
                body.extend(vec![0xEA; rng.below(6) as usize]);
                body.extend([0xAD, result, 0x42, 0x8D, store as u8, (store >> 8) as u8]);
                store += 2;
            }
            96..=97 => {
                // A division, then before its end an indexed read that crosses a page with
                // 8-bit index registers, or a change of D before a read of the direct page;
                // then its quotient.
                body.extend([0x8D, 0x06, 0x42]);
                if rng.below(2) == 0 {
                    body.extend(if x8 { vec![0xA2, 0x0A] } else { vec![0xA2, 0x0A, 0x00] });
                    body.extend([0xBD, 0xF8, 0x00]);
                } else {
                    // TDC; EOR #3; TCD; LDA $10; TDC; EOR #3; TCD.
                    let eor: &[u8] = if m8 { &[0x49, 0x03] } else { &[0x49, 0x03, 0x00] };
                    body.push(0x7B);
                    body.extend_from_slice(eor);
                    body.extend([0x5B, 0xA5, 0x10, 0x7B]);
                    body.extend_from_slice(eor);
                    body.push(0x5B);
                }
                body.extend([0xAD, 0x14, 0x42, 0x8D, store as u8, (store >> 8) as u8]);
                store += 2;
            }
            _ => {
                // For a while, data bank $7E: the addresses of the registers are WRAM there.
                body.extend([0xF4, 0x7E, 0x7E, 0xAB, 0xAB, 0x8D, 0x03, 0x42, 0xAD, 0x16, 0x42]);
                body.extend([0xF4, 0x00, 0x00, 0xAB, 0xAB]);
            }
        }
    }
    // 16-bit again, and around.
    let bank: u32 = if fast { 0x80_0000 } else { 0 };
    let mut code: Vec<u8> = vec![
        0x78,
        0x18,
        0xFB, // SEI; CLC; XCE
        0xC2,
        0x30, // REP #$30
        0xA2,
        0x00,
        0x1F,
        0x9A, // LDX #$1F00; TXS
        0xF4,
        0x00,
        0x00,
        0xAB,
        0xAB, // PEA $0000; PLB; PLB
        0xF4,
        u8::from(odd_d) * 3,
        0x00,
        0x2B, // PEA d; PLD
        0xA9,
        0x00,
        0x00,
        0x85,
        0x20, // LDA #0; STA $20: the pointer of (dp),Y
    ];
    let htime = 20 + rng.below(300) as u16;
    code.extend([0xA9, htime as u8, (htime >> 8) as u8, 0x8D, 0x07, 0x42]); // LDA #htime; STA $4207
    code.extend([0xE2, 0x20, 0xA9, u8::from(fast), 0x8D, 0x0D, 0x42]); // SEP #$20; MEMSEL
    code.extend([0xA9, 0x10, 0x8D, 0x00, 0x42, 0xC2, 0x20, 0x58]); // H-IRQ on; REP #$20; CLI
    let start = bank | (0x8000 + code.len() as u32 + 4);
    code.extend([0x5C, start as u8, (start >> 8) as u8, (start >> 16) as u8]); // JML start
    body.extend([0xC2, 0x30, 0x5C, start as u8, (start >> 8) as u8, (start >> 16) as u8]);
    code.extend_from_slice(&body);
    let mut rom = vec![0u8; 0x2_0000];
    assert!(code.len() < 0x1000, "{} bytes", code.len());
    rom[..code.len()].copy_from_slice(&code);
    // JSR $9000: a product read in the call.
    rom[0x1000..0x1005].copy_from_slice(&[0xEA, 0xAD, 0x16, 0x42, 0x60]);
    // The IRQ's handler: PHA; LDA $4211; LDA $4216; STA $0600; PLA; RTI.
    rom[0x1100..0x110C].copy_from_slice(&[0x48, 0xAD, 0x11, 0x42, 0xAD, 0x16, 0x42, 0x8D, 0x00, 0x06, 0x68, 0x40]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT ALU        ");
    rom[h + 0x15] = 0x30;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2E..h + 0x30].copy_from_slice(&[0x00, 0x91]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn programs_that_multiply_and_divide_run_alike_on_both_engines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let seeds: Vec<u64> = (1..=48).collect();
    ok_test::each(&seeds, |&seed| {
        let (odd_d, fast) = (seed % 2 == 0, seed % 3 == 0);
        let cart = alu_program(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), odd_d, fast);
        let mut interp = Snes::new(&cart, None).unwrap();
        let mut jitted = Snes::new(&cart, None).unwrap();
        let mut jit = Jit::new(LINKED).unwrap();
        for frame in 0..6 {
            interp.run_frame();
            jit.run_frame(&mut jitted);
            if interp.save_state() != jitted.save_state() {
                panic!(
                    "seed {seed} (D odd: {odd_d}, fast: {fast}), frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  {:?}\n  JIT:         {:?} clock {}\n  {:?}",
                    interp.cpu, interp.bus.clock, interp.bus.io, jitted.cpu, jitted.bus.clock, jitted.bus.io
                );
            }
        }
        // Block by block.
        let mut jit = Jit::new(UNLINKED).unwrap();
        for frame in 0..2 {
            if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
                panic!("seed {seed} (D odd: {odd_d}, fast: {fast}), frame {frame}: {detail}");
            }
        }
    });
}

/// Code at $8000 of a LoROM image, with labels.
struct Code(Vec<u8>);

impl Code {
    /// The address of the next byte in bank $00.
    fn here(&self) -> u16 {
        0x8000 + self.0.len() as u16
    }

    fn op(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    /// The branch `op` to `to`.
    fn branch(&mut self, op: u8, to: u16) {
        let offset = i32::from(to) - i32::from(self.here()) - 2;
        self.op(&[op, offset as i8 as u8]);
    }

    /// A loop of `insns` and the branch `op` back to the first.
    fn poll(&mut self, insns: &[&[u8]], op: u8) {
        let start = self.here();
        for insn in insns {
            self.op(insn);
        }
        self.branch(op, start);
    }
}

/// A program that waits in polling loops of $4210, $4211 and $4212 of every form that the
/// JIT skips, and of some that it does not, while NMIs, the timer's IRQs (taken or not), the
/// automatic controller read and HDMA come; from ROM in bank $00 and, with MEMSEL set, in
/// bank $80 every other time.
fn polling_program() -> Cartridge {
    const BPL: u8 = 0x10;
    const BMI: u8 = 0x30;
    const BVC: u8 = 0x50;
    const BVS: u8 = 0x70;
    const BCC: u8 = 0x90;
    const BCS: u8 = 0xB0;
    const BNE: u8 = 0xD0;
    const BEQ: u8 = 0xF0;
    let mut c = Code(Vec::new());
    // Native mode, 8-bit A, 16-bit X and Y, the stack at $1F00.
    c.op(&[0x18, 0xFB, 0xC2, 0x10, 0xE2, 0x20, 0xA2, 0x00, 0x1F, 0x9A]);
    // HDMA channel 0 from the table at $00:9000 to $2132; the timer at dot 200 of every line;
    // MEMSEL.
    c.op(&[0x9C, 0x00, 0x43, 0xA9, 0x32, 0x8D, 0x01, 0x43, 0xA2, 0x00, 0x90, 0x8E, 0x02, 0x43]);
    c.op(&[0x9C, 0x04, 0x43, 0xA9, 0x01, 0x8D, 0x0C, 0x42]);
    c.op(&[0xA9, 200, 0x8D, 0x07, 0x42, 0x9C, 0x08, 0x42, 0xA9, 0x01, 0x8D, 0x0D, 0x42]);
    let main = c.here();
    // NMI, the timer's IRQ and the controller read on: the NMI flag, the read's start and
    // end, vblank's end.
    c.op(&[0xA9, 0x91, 0x8D, 0x00, 0x42]);
    c.poll(&[&[0x2C, 0x10, 0x42]], BPL);
    c.poll(&[&[0xAD, 0x12, 0x42], &[0x4A]], BCC);
    c.poll(&[&[0xAD, 0x12, 0x42], &[0x4A]], BCS);
    c.poll(&[&[0x2C, 0x12, 0x42]], BMI);
    // 16 lines: hblank's end and start, the timer's flag (I is set).
    c.op(&[0xA2, 0x10, 0x00]);
    let lines = c.here();
    c.poll(&[&[0x2C, 0x12, 0x42]], BVS);
    c.poll(&[&[0x2C, 0x12, 0x42]], BVC);
    c.poll(&[&[0xAD, 0x11, 0x42]], BPL);
    c.op(&[0xCA]);
    c.branch(BNE, lines);
    // Without NMI: vblank by a long address, the NMI flag, vblank's end; then with 8-bit
    // index registers, hblank (or vblank) by LDY and CPY.
    c.op(&[0xA9, 0x11, 0x8D, 0x00, 0x42]);
    c.poll(&[&[0xAF, 0x12, 0x42, 0x00], &[0x29, 0x80]], BEQ);
    c.poll(&[&[0xAD, 0x10, 0x42]], BPL);
    c.poll(&[&[0x2C, 0x12, 0x42]], BMI);
    c.op(&[0xE2, 0x10]);
    c.poll(&[&[0xAC, 0x12, 0x42], &[0xC0, 0x40]], BCC);
    c.op(&[0xC2, 0x10]);
    // 8 lines with the timer's IRQ taken: hblank's end and start; then 16-bit reads: of $4212
    // and $4213, which the bus cannot forecast (compiled), for hblank's end; of $4211 and
    // $4212 for its start; of $4210 and $4211 for the timer's flag.
    c.op(&[0x58, 0xA2, 0x08, 0x00]);
    let lines = c.here();
    c.poll(&[&[0x2C, 0x12, 0x42]], BVS);
    c.poll(&[&[0x2C, 0x12, 0x42]], BVC);
    c.op(&[0xCA]);
    c.branch(BNE, lines);
    c.op(&[0x78, 0xC2, 0x20]);
    c.poll(&[&[0xAD, 0x12, 0x42], &[0x29, 0x40, 0x00]], BNE);
    c.poll(&[&[0xAD, 0x11, 0x42], &[0x29, 0x00, 0x40]], BEQ);
    c.poll(&[&[0x2C, 0x10, 0x42]], BPL);
    c.op(&[0xE2, 0x20]);
    // Around again, in bank $80 every other time.
    c.op(&[0xE6, 0x10, 0xA5, 0x10, 0x4A]);
    c.op(&[BCS, 4, 0x5C, main as u8, (main >> 8) as u8, 0x00, 0x5C, main as u8, (main >> 8) as u8, 0x80]);
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    // The HDMA table, the NMI handler (RTI), the IRQ handler (which acknowledges it).
    rom[0x1000..0x1007].copy_from_slice(&[0x10, 0x3F, 0x20, 0x1F, 0x01, 0x5F, 0x00]);
    rom[0x1100] = 0x40;
    rom[0x1200..0x1206].copy_from_slice(&[0x48, 0xAD, 0x11, 0x42, 0x68, 0x40]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT POLL       ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2A..h + 0x2C].copy_from_slice(&[0x00, 0x91]);
    rom[h + 0x2E..h + 0x30].copy_from_slice(&[0x00, 0x92]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn polling_loops_run_alike_on_both_engines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = polling_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..24 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    let s = jit.stats();
    assert!(s.skipped > s.interpreted, "{s:?}");
    assert!(interp.bus.peek(0x10) > 8, "the program went around {} times", interp.bus.peek(0x10));
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..8 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
    assert!(jit.stats().skipped > 0);
}

/// A program that waits from power-on for the S-SMP's IPL to write $AA to port 0, with 16-bit
/// reads of ports 0 and 1 (port 1 is still 0 then: the IPL writes $BB to it next), and stops.
/// `nops` NOPs and `bits` BITs of $2100 before the loop move its reads among the S-SMP's
/// cycles.
fn handshake_program(nops: usize, bits: usize) -> Cartridge {
    let mut c = Code(Vec::new());
    // Native mode, 16-bit A.
    c.op(&[0x78, 0x18, 0xFB, 0xC2, 0x20]);
    for _ in 0..nops {
        c.op(&[0xEA]);
    }
    for _ in 0..bits {
        c.op(&[0x2C, 0x00, 0x21]);
    }
    c.op(&[0xA9, 0xAA, 0x00]);
    c.poll(&[&[0xCD, 0x40, 0x21]], 0xD0);
    c.op(&[0xDB]);
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT HANDSHAKE  ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

/// An iteration of a polling loop of the S-SMP's ports may read one before the S-SMP, catching
/// up at a later read of the iteration, writes it: the iterations after it read it written, and
/// the JIT goes past none that would not.
#[test]
fn polling_loops_of_the_ports_see_a_write_between_their_reads() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let mut skipped = 0;
    // A NOP takes 14 master cycles, a BIT 36, and the S-SMP's cycle about 21: these put the
    // loop's reads at every master cycle of it.
    for nops in 0..3 {
        for bits in 0..7 {
            let cart = handshake_program(nops, bits);
            let mut interp = Snes::new(&cart, None).unwrap();
            let mut jitted = Snes::new(&cart, None).unwrap();
            let mut jit = Jit::new(UNLINKED).unwrap();
            if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
                panic!("{nops} NOPs and {bits} BITs: {detail}");
            }
            assert!(interp.cpu.stopped, "{nops} NOPs and {bits} BITs: the IPL wrote $AA in the first frame");
            skipped += jit.stats().skipped;
        }
    }
    assert!(skipped > 0);
}

/// A program that waits most of each frame in polling loops of $4210 and $4211 that the JIT
/// goes past through the events of many lines: the NMI flag, set as vblank starts (NMI
/// disabled), and the timer's flag, set at line 100 (I set); while HDMA runs in the first 32
/// lines, the automatic controller read in vblank.
fn long_polling_program() -> Cartridge {
    const BPL: u8 = 0x10;
    let mut c = Code(Vec::new());
    // Native mode, 8-bit A, 16-bit X and Y, the stack at $1F00.
    c.op(&[0x78, 0x18, 0xFB, 0xC2, 0x10, 0xE2, 0x20, 0xA2, 0x00, 0x1F, 0x9A]);
    // HDMA channel 0 from the table at $00:9000 to $2132; the timer at line 100.
    c.op(&[0x9C, 0x00, 0x43, 0xA9, 0x32, 0x8D, 0x01, 0x43, 0xA2, 0x00, 0x90, 0x8E, 0x02, 0x43]);
    c.op(&[0x9C, 0x04, 0x43, 0xA9, 0x01, 0x8D, 0x0C, 0x42]);
    c.op(&[0xA9, 100, 0x8D, 0x09, 0x42, 0x9C, 0x0A, 0x42]);
    // The timer's IRQ at VTIME and the controller read on.
    c.op(&[0xA9, 0x21, 0x8D, 0x00, 0x42]);
    let main = c.here();
    c.poll(&[&[0xAD, 0x10, 0x42]], BPL);
    c.poll(&[&[0x2C, 0x11, 0x42]], BPL);
    c.op(&[0xE6, 0x10]);
    c.branch(0x80, main);
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    // The HDMA table: 32 lines, then the end.
    rom[0x1000..0x1003].copy_from_slice(&[0x20, 0x1F, 0x00]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT LONG POLL  ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn polling_loops_go_past_the_events_of_lines_alike() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = long_polling_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    let frames = 12;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    assert!(interp.bus.peek(0x10) >= 10, "the program went around {} times", interp.bus.peek(0x10));
    // An iteration run at each event of the lines would make some 3000 instructions a frame.
    let s = jit.stats();
    assert!(s.interpreted < 500 * frames, "{s:?}");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..4 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A program that waits for vblank most of each frame, a frame for each, in polling loops of
/// $4212 whose iterations go on alike whatever hblank flag they read (into A, into V, into Z
/// by BIT with A $80, masked away, by a long address, by a 16-bit read of $4211 and $4212), and
/// in one that does not (ORA, which keeps the flag once read); between them, for vblank's end
/// with the automatic controller read in vblank, then once for hblank or vblank. HDMA runs in
/// the first 32 lines.
fn hblank_polling_program() -> Cartridge {
    const BPL: u8 = 0x10;
    const BMI: u8 = 0x30;
    const BEQ: u8 = 0xF0;
    let mut c = Code(Vec::new());
    // Native mode, 8-bit A, 16-bit X and Y, the stack at $1F00.
    c.op(&[0x78, 0x18, 0xFB, 0xC2, 0x10, 0xE2, 0x20, 0xA2, 0x00, 0x1F, 0x9A]);
    // HDMA channel 0 from the table at $00:9000 to $2132; the controller read on.
    c.op(&[0x9C, 0x00, 0x43, 0xA9, 0x32, 0x8D, 0x01, 0x43, 0xA2, 0x00, 0x90, 0x8E, 0x02, 0x43]);
    c.op(&[0x9C, 0x04, 0x43, 0xA9, 0x01, 0x8D, 0x0C, 0x42, 0x8D, 0x00, 0x42]);
    let main = c.here();
    let vblank_end = |c: &mut Code| c.poll(&[&[0x2C, 0x12, 0x42]], BMI);
    vblank_end(&mut c);
    c.poll(&[&[0xAD, 0x12, 0x42]], BPL);
    vblank_end(&mut c);
    c.op(&[0xA9, 0x00]);
    c.poll(&[&[0x2C, 0x12, 0x42]], BPL);
    vblank_end(&mut c);
    c.op(&[0xA9, 0x80]);
    c.poll(&[&[0x2C, 0x12, 0x42]], BEQ);
    vblank_end(&mut c);
    c.poll(&[&[0xAD, 0x12, 0x42], &[0x29, 0x80]], BEQ);
    vblank_end(&mut c);
    c.poll(&[&[0xAF, 0x12, 0x42, 0x00]], BPL);
    vblank_end(&mut c);
    c.op(&[0xC2, 0x20]);
    c.poll(&[&[0xAD, 0x11, 0x42]], BPL);
    c.op(&[0xE2, 0x20]);
    vblank_end(&mut c);
    c.op(&[0xA9, 0x00]);
    c.poll(&[&[0x0D, 0x12, 0x42]], BPL);
    vblank_end(&mut c);
    c.poll(&[&[0xAD, 0x12, 0x42], &[0x29, 0xC0]], BEQ);
    c.op(&[0xE6, 0x10]);
    c.branch(0x80, main);
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    // The HDMA table: 32 lines, then the end.
    rom[0x1000..0x1003].copy_from_slice(&[0x20, 0x1F, 0x00]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT HBLANK POLL");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn polling_loops_of_4212_go_past_its_hblank_flag_alike() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = hblank_polling_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    let frames = 24;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    assert!(interp.bus.peek(0x10) >= 2, "the program went around {} times", interp.bus.peek(0x10));
    // An iteration run at each change of the flag and at each event of the lines would make
    // some 3700 instructions a frame.
    let s = jit.stats();
    assert!(s.interpreted < 500 * frames, "{s:?}");
    // Block by block, which compares the processors after each skip: one that left A or V
    // as an iteration other than the last read them would differ.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..10 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A 2 MiB SA-1 cartridge with 8 KiB of BW-RAM. The S-CPU works in WRAM in a loop (compiled
/// code) that reaches I-RAM and BW-RAM (the interpreter, which the SA-1 catches up with),
/// interrupts the SA-1, and switches the Super MMC's bank D between blocks 0 and 1, reading
/// it back (ROM mapped anew); its IRQ handler counts the SA-1's answers. The SA-1 counts in
/// I-RAM and BW-RAM, and answers each IRQ with one to the S-CPU.
fn sa1_program() -> Cartridge {
    let cpu: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, // REP #$10
        0xE2, 0x20, // SEP #$20
        0xA2, 0xFF, 0x1F, // LDX #$1FFF
        0x9A, // TXS
        // The SA-1's vectors: reset $C000, IRQ $C800; release it.
        0xA9, 0x00, 0x8D, 0x03, 0x22, 0xA9, 0xC0, 0x8D, 0x04, 0x22, // CRV
        0xA9, 0x00, 0x8D, 0x07, 0x22, 0xA9, 0xC8, 0x8D, 0x08, 0x22, // CIV
        0x9C, 0x00, 0x22, // STZ $2200
        0xA9, 0x80, 0x8D, 0x01, 0x22, // LDA #$80; STA $2201
        0x58, // CLI
        // loop ($8028):
        0xA2, 0x40, 0x00, // LDX #$0040
        // inner ($802B):
        0xEE, 0x10, 0x00, // INC $0010
        0xAD, 0x10, 0x00, // LDA $0010
        0x18, 0x6D, 0x11, 0x00, // CLC; ADC $0011
        0x8D, 0x11, 0x00, // STA $0011
        0x8D, 0x10, 0x30, // STA $3010
        0xAF, 0x20, 0x00, 0x40, // LDA $40:0020
        0x8D, 0x15, 0x00, // STA $0015
        0xCA, // DEX
        0xD0, 0xE6, // BNE inner
        0xA9, 0x80, 0x8D, 0x00, 0x22, // LDA #$80; STA $2200
        0xEE, 0x12, 0x00, // INC $0012
        0xAD, 0x12, 0x00, // LDA $0012
        0x29, 0x01, 0x09, 0x80, // AND #$01; ORA #$80
        0x8D, 0x21, 0x22, // STA $2221
        0xAF, 0x00, 0x80, 0x20, // LDA $20:8000
        0x8D, 0x13, 0x00, // STA $0013
        0x4C, 0x28, 0x80, // JMP loop
    ];
    let irq: &[u8] = &[
        0xEE, 0x14, 0x00, // INC $0014
        0xA9, 0x80, 0x8D, 0x02, 0x22, // LDA #$80; STA $2202
        0x40, // RTI
    ];
    let sa1: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, 0xE2, 0x20, // REP #$10; SEP #$20
        0xA2, 0xFF, 0x07, 0x9A, // LDX #$07FF; TXS
        0xA9, 0x80, 0x8D, 0x0A, 0x22, // LDA #$80; STA $220A
        0x58, // CLI
        // loop:
        0xEE, 0x00, 0x04, // INC $0400
        0xAD, 0x00, 0x04, // LDA $0400
        0x8F, 0x20, 0x00, 0x40, // STA $40:0020
        0x80, 0xF4, // BRA loop
    ];
    let sa1_irq: &[u8] = &[
        0xA9, 0x80, 0x8D, 0x0B, 0x22, // LDA #$80; STA $220B
        0xA9, 0x80, 0x8D, 0x09, 0x22, // LDA #$80; STA $2209
        0x40, // RTI
    ];
    let mut rom = vec![0u8; 0x20_0000];
    for (at, bytes) in [(0, cpu), (0x1800, irq), (0x4000, sa1), (0x4800, sa1_irq)] {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }
    rom[0x10_0000] = 0xB1;
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT SA-1       ");
    rom[h + 0x15] = 0x23;
    rom[h + 0x16] = 0x34;
    rom[h + 0x17] = 0x0B;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2E..h + 0x30].copy_from_slice(&0x9800u16.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn programs_with_an_sa1_run_alike_on_both_engines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = sa1_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..12 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    assert_eq!(jitted.cpu.pb, 0, "{:?}", jitted.cpu);
    let answers = jitted.bus.peek(0x7E_0014);
    assert!(answers > 4, "the SA-1 answered {answers} times");
    assert!(jitted.bus.map_generation > 4, "bank D was switched {} times", jitted.bus.map_generation);
    // The program is not in bank D: what was compiled stays as the bank switches.
    let s = jit.stats();
    assert!(s.dispatches > 1000 && s.blocks_compiled < jitted.bus.map_generation, "{s:?}");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..4 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A 2 MiB SA-1 cartridge whose processors hand each other work and wait for each other in
/// polling loops of I-RAM and of the chip's registers. The S-CPU bumps a command in I-RAM and
/// waits for the SA-1's answers: a byte of I-RAM, the IRQ flag of $2300 (with the S-CPU's
/// IRQ from the chip disabled), the high byte of a 16-bit word of I-RAM; then it waits for its
/// NMI handler to set the high byte of another, and counts its rounds in WRAM. The SA-1 waits
/// for the command to change, then answers each after a while (loops that count down), and
/// waits again while the S-CPU waits for the NMI; with `timer`, its timer interrupts it 100
/// dots into every line, which it counts in I-RAM. With `wram`, the S-CPU waits for the IRQ
/// flag in WRAM, with a 16-bit BIT of $2300 at $0014 that it has copied there, for some 90
/// lines in which the SA-1 counts down before it sets the flag, and for the byte of I-RAM
/// with a loop at $001C, for some 4 lines in which it counts down.
fn sa1_polling_program(timer: bool, wram: bool) -> Cartridge {
    let mut cpu = vec![
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, // REP #$10
        0xE2, 0x20, // SEP #$20
        0xA2, 0xFF, 0x1F, // LDX #$1FFF
        0x9A, // TXS
        // The SA-1's vectors: reset $C000, IRQ $C800; release it.
        0xA9, 0x00, 0x8D, 0x03, 0x22, 0xA9, 0xC0, 0x8D, 0x04, 0x22, // CRV
        0xA9, 0x00, 0x8D, 0x07, 0x22, 0xA9, 0xC8, 0x8D, 0x08, 0x22, // CIV
        0x9C, 0x00, 0x22, // STZ $2200
        0xA9, 0x80, 0x8D, 0x00, 0x42, // LDA #$80; STA $4200
    ];
    if wram {
        // At $0014: BIT $2300; BEQ back to it; SEP #$20; RTS. At $001C: LDA $3001; BEQ back
        // to it; RTS.
        let code = [0x2C, 0x00, 0x23, 0xF0, 0xFB, 0xE2, 0x20, 0x60, 0xAD, 0x01, 0x30, 0xF0, 0xFB, 0x60];
        for (i, byte) in code.into_iter().enumerate() {
            cpu.extend([0xA9, byte, 0x8D, 0x14 + i as u8, 0x00]); // LDA #byte; STA $0014+i
        }
    }
    let round = 0x8000 + cpu.len() as u16;
    cpu.extend([0xEE, 0x00, 0x30]); // INC $3000
    if wram {
        cpu.extend([0x20, 0x1C, 0x00]); // JSR $001C
    } else {
        cpu.extend([0xAD, 0x01, 0x30, 0xF0, 0xFB]); // LDA $3001; BEQ
    }
    cpu.extend([0x9C, 0x01, 0x30]); // STZ $3001
    if wram {
        cpu.extend([0xC2, 0x20, 0xA9, 0x80, 0x00, 0x20, 0x14, 0x00]); // REP #$20; LDA #$0080; JSR $0014
    } else {
        cpu.extend([0x2C, 0x00, 0x23, 0x10, 0xFB]); // BIT $2300; BPL
    }
    cpu.extend([
        0xA9,
        0x80,
        0x8D,
        0x02,
        0x22, // LDA #$80; STA $2202
        0xC2,
        0x20, // REP #$20
        0xAD,
        0x04,
        0x30,
        0xF0,
        0xFB, // LDA $3004; BEQ
        0x9C,
        0x04,
        0x30, // STZ $3004
        0xAD,
        0x06,
        0x30,
        0xF0,
        0xFB, // LDA $3006; BEQ
        0x9C,
        0x06,
        0x30, // STZ $3006
        0xE2,
        0x20, // SEP #$20
        0xEE,
        0x10,
        0x00, // INC $0010
        0x4C,
        round as u8,
        (round >> 8) as u8, // JMP back to the INC $3000
    ]);
    let nmi: &[u8] = &[
        0xE2, 0x20, 0x48, // SEP #$20; PHA
        0xA9, 0x01, 0x8D, 0x07, 0x30, // LDA #$01; STA $3007
        0xAD, 0x10, 0x42, // LDA $4210
        0x68, 0x40, // PLA; RTI
    ];
    let tmc = u8::from(timer);
    let work = if wram { 0x30 } else { 0x01 };
    let sa1: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, 0xE2, 0x20, // REP #$10; SEP #$20
        0xA2, 0xFF, 0x07, 0x9A, // LDX #$07FF; TXS
        // The timer's IRQ, 100 dots into each line.
        0xA9, 0x40, 0x8D, 0x0A, 0x22, // LDA #$40; STA $220A
        0xA9, 0x64, 0x8D, 0x12, 0x22, 0x9C, 0x13, 0x22, // LDA #100; STA $2212; STZ $2213
        0xA9, tmc, 0x8D, 0x10, 0x22, // LDA #$01 (#$00 without the timer); STA $2210
        0x58, // CLI
        // loop ($C01E):
        0xAD, 0x00, 0x30, 0xCD, 0x02, 0x30, 0xF0, 0xF8, // LDA $3000; CMP $3002; BEQ loop
        0x8D, 0x02, 0x30, // STA $3002
        0xA2, 0x00, 0x02, 0xCA, 0xD0, 0xFD, // LDX #$0200; DEX; BNE
        0xA9, 0x01, 0x8D, 0x01, 0x30, // LDA #$01; STA $3001
        0xA2, 0x80, work, 0xCA, 0xD0, 0xFD, // LDX #$0180 (#$3080 with `wram`); DEX; BNE
        0xA9, 0x80, 0x8D, 0x09, 0x22, // LDA #$80; STA $2209
        0xA2, 0x00, 0x01, 0xCA, 0xD0, 0xFD, // LDX #$0100; DEX; BNE
        0xA9, 0x01, 0x8D, 0x05, 0x30, // LDA #$01; STA $3005
        0x80, 0xD2, // BRA loop
    ];
    let sa1_irq: &[u8] = &[
        0x48, // PHA
        0xA9, 0x40, 0x8D, 0x0B, 0x22, // LDA #$40; STA $220B
        0xEE, 0x10, 0x30, // INC $3010
        0x68, // PLA
        0x40, // RTI
    ];
    let mut rom = vec![0u8; 0x20_0000];
    for (at, bytes) in [(0, &cpu[..]), (0x1800, nmi), (0x4000, sa1), (0x4800, sa1_irq)] {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT SA-1 POLL  ");
    rom[h + 0x15] = 0x23;
    rom[h + 0x16] = 0x34;
    rom[h + 0x17] = 0x0B;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2A..h + 0x2C].copy_from_slice(&0x9800u16.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn polling_loops_of_the_sa1s_memories_run_alike_on_both_engines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = sa1_polling_program(true, false);
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..12 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    let s = jit.stats();
    assert!(s.skipped > 10_000, "{s:?}");
    let rounds = jitted.bus.peek(0x7E_0010);
    assert!(rounds >= 10, "the processors went around {rounds} times");
    let irqs = jitted.bus.sa1.as_deref().unwrap().iram[0x10];
    assert!(irqs > 0, "the SA-1's timer interrupted it");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..4 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
    assert!(jit.stats().skipped > 0);
}

/// Without its timer, the SA-1 waits for a command as long as the S-CPU waits for its NMI,
/// which goes past the events of the lines in between, the SA-1's periodic catching up among
/// them, and has it catch up once.
#[test]
fn polling_loops_go_past_the_lines_in_which_the_sa1_waits_alike() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = sa1_polling_program(false, false);
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    let frames = 12;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    let rounds = jitted.bus.peek(0x7E_0010);
    assert!(rounds >= 10, "the processors went around {rounds} times");
    // An iteration run at each event of the lines, among them the SA-1's periodic catching up
    // four times a line, would make some 6000 instructions a frame.
    let s = jit.stats();
    assert!(s.interpreted < 1000 * frames, "{s:?}");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..4 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// The S-CPU waits for the SA-1's IRQ flag and for a byte of I-RAM in WRAM, as the SA-1 works:
/// the SA-1 runs ahead, or catches up as each read would, while the JIT goes past the loop's
/// iterations.
#[test]
fn polling_loops_of_sfr_in_wram_run_alike_on_both_engines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = sa1_polling_program(true, true);
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    let frames = 12;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    let rounds = jitted.bus.peek(0x7E_0010);
    assert!(rounds >= 10, "the processors went around {rounds} times");
    // Unskipped, the loop would make some 2000 iterations a frame.
    let s = jit.stats();
    assert!(s.skipped > 2000 * frames, "{s:?}");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..4 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A 2 MiB SA-1 cartridge whose S-CPU, once a frame, sets a command in I-RAM and waits for
/// the SA-1 to set another byte of it (in a loop from ROM made longer by two XBA), counts its
/// rounds in WRAM and waits for the next frame, leaving the SA-1 alone. The SA-1 waits for the
/// command in a short polling loop of I-RAM, clears it, counts down by one more than for the
/// one before (from 1 to 256, over and over), sets the byte and goes back to its loop at once,
/// where it is soon found waiting quiet. The S-CPU's IRQ from the chip is enabled (but not
/// taken, the flag I being set), and as the SA-1 may request it, its periodic event comes
/// every 341 master cycles: in some rounds after the SA-1 has set the byte and is found
/// waiting, before the S-CPU's read that sees the byte, which leaves the SA-1 behind.
fn sa1_handshake_program() -> Cartridge {
    let cpu: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, 0xE2, 0x20, // REP #$10; SEP #$20
        0xA2, 0xFF, 0x1F, 0x9A, // LDX #$1FFF; TXS
        0x9C, 0x10, 0x00, // STZ $0010
        // The SA-1's reset vector: $C000; release it; enable its IRQ of the S-CPU.
        0xA9, 0x00, 0x8D, 0x03, 0x22, 0xA9, 0xC0, 0x8D, 0x04, 0x22, // CRV
        0x9C, 0x00, 0x22, // STZ $2200
        0xA9, 0x80, 0x8D, 0x01, 0x22, // LDA #$80; STA $2201
        // round ($8020):
        0x9C, 0x01, 0x30, // STZ $3001
        0xA9, 0x01, 0x8D, 0x00, 0x30, // LDA #$01; STA $3000
        0xAD, 0x01, 0x30, 0xEB, 0xEB, 0xF0, 0xF9, // LDA $3001; XBA; XBA; BEQ
        0xEE, 0x10, 0x00, // INC $0010
        // The end of the frame, which comes in vblank, then the end of vblank.
        0xAD, 0x12, 0x42, 0x10, 0xFB, // LDA $4212; BPL
        0xAD, 0x12, 0x42, 0x30, 0xFB, // LDA $4212; BMI
        0x4C, 0x20, 0x80, // JMP round
    ];
    let sa1: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, 0xE2, 0x20, // REP #$10; SEP #$20
        0xA2, 0xFF, 0x07, 0x9A, // LDX #$07FF; TXS
        // loop ($C00B), with the direct page at I-RAM's start:
        0xA5, 0x00, 0xF0, 0xFC, // LDA $00; BEQ loop
        0x64, 0x00, // STZ $00
        0xE6, 0x04, // INC $04
        0xA6, 0x04, 0xCA, 0xD0, 0xFD, // LDX $04 (and $05, 0); DEX; BNE
        0xA9, 0x01, 0x85, 0x01, // LDA #$01; STA $01
        0x80, 0xED, // BRA loop
    ];
    let mut rom = vec![0u8; 0x20_0000];
    for (at, bytes) in [(0, cpu), (0x4000, sa1)] {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT SA-1 SHAKE ");
    rom[h + 0x15] = 0x23;
    rom[h + 0x16] = 0x34;
    rom[h + 0x17] = 0x0B;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

/// The routines that each processor calls in a frame of [`sa1_calls_program`], one after the other,
/// and how often.
const ROUTINES: u16 = 20;
const PASSES: u8 = 5;

/// A program that has the S-CPU and the SA-1 call [`ROUTINES`] routines in ROM [`PASSES`] times in
/// each frame: more than twice as many blocks, as each return leads to another.
fn sa1_calls_program() -> Cartridge {
    let cpu: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, 0xE2, 0x20, // REP #$10; SEP #$20
        0xA2, 0xFF, 0x1F, 0x9A, // LDX #$1FFF; TXS
        // The SA-1's reset vector: $C000; release it.
        0xA9, 0x00, 0x8D, 0x03, 0x22, 0xA9, 0xC0, 0x8D, 0x04, 0x22, // CRV
        0x9C, 0x00, 0x22, // STZ $2200
        // frame ($8018):
        0xA9, 0x01, 0x8D, 0x00, 0x30, // LDA #$01; STA $3000
        0x20, 0x00, 0x91, // JSR $9100
        0xAD, 0x12, 0x42, 0x10, 0xFB, // LDA $4212; BPL
        0xAD, 0x12, 0x42, 0x30, 0xFB, // LDA $4212; BMI
        0x4C, 0x18, 0x80, // JMP frame
    ];
    let sa1: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, 0xE2, 0x20, // REP #$10; SEP #$20
        0xA2, 0xFF, 0x07, 0x9A, // LDX #$07FF; TXS
        // wait ($C00B), with the direct page at I-RAM's start:
        0xA5, 0x00, 0xF0, 0xFC, // LDA $00; BEQ wait
        0x64, 0x00, // STZ $00
        0x20, 0x00, 0x91, // JSR $9100
        0x80, 0xF5, // BRA wait
    ];
    let mut calls = vec![0xA0, PASSES, 0x00]; // LDY #PASSES
    for n in 0..ROUTINES {
        let [lo, hi] = (0x9000 + 3 * n).to_le_bytes();
        calls.extend([0x20, lo, hi]); // JSR
    }
    calls.extend([0x88, 0xD0, (-3 * i32::from(ROUTINES) - 3) as u8, 0x60]); // DEY; BNE; RTS
    let routines = [0xE6, 0x20, 0x60].repeat(ROUTINES.into()); // INC $20; RTS
    let mut rom = vec![0u8; 0x20_0000];
    for (at, bytes) in [(0, cpu), (0x1000, &routines), (0x1100, &calls), (0x4000, sa1)] {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT SA-1 CALLS ");
    rom[h + 0x15] = 0x23;
    rom[h + 0x16] = 0x34;
    rom[h + 0x17] = 0x0B;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

/// Of the code that a scene starts with, some is compiled in each frame, on both processors.
#[test]
fn new_code_is_compiled_over_some_frames() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = sa1_calls_program();
    let (mut interp, mut jitted) = (Snes::new(&cart, None).unwrap(), Snes::new(&cart, None).unwrap());
    let mut jit = Jit::new(JitConfig { eager: false, ..LINKED }).unwrap();
    let mut before = [0; 2];
    let blocks = [(); 5].map(|()| {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "the consoles differ");
        let s = jit.stats();
        let compiled = [s.blocks_compiled, s.sa1.blocks_compiled];
        let before = std::mem::replace(&mut before, compiled);
        [0, 1].map(|n| compiled[n] - before[n])
    });
    let all = 2 * u64::from(ROUTINES);
    assert!(blocks.iter().flatten().all(|&n| n < all / 2), "in each frame: {blocks:?}");
    assert!(before.iter().all(|&n| n >= all), "in all: {blocks:?}");
}

/// The S-CPU's reads of a byte of I-RAM have the SA-1 catch up where the JIT goes past them
/// as they would, and its periodic events as they would: where one comes between two reads,
/// the SA-1, quiet again, is left behind by the read after it.
#[test]
fn polling_loops_of_i_ram_see_the_sa1_as_of_their_reads() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = sa1_handshake_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    let frames = 120;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    // A round a frame, but in the first.
    let rounds = jitted.bus.peek(0x7E_0010);
    assert!(rounds >= frames - 2, "the processors went around {rounds} times");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..4 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A loop in which the S-CPU waits for the SA-1 to set the two bytes at $3001 of I-RAM, or one of
/// them ([`sa1_waits_program`]).
struct Sa1Wait {
    what: &'static str,
    /// Called with 8-bit A and D holding `d`, it returns with 16-bit A holding what it has seen.
    code: &'static [u8],
    wram: bool,
    d: u16,
    /// The bytes that the SA-1 sets in turn, two by two.
    values: [u8; 8],
}

const SA1_WAITS: [Sa1Wait; 4] = [
    Sa1Wait {
        what: "a byte, from ROM",
        // LDA $3001; BEQ; REP #$20; AND #$00FF; RTS.
        code: &[0xAD, 0x01, 0x30, 0xF0, 0xFB, 0xC2, 0x20, 0x29, 0xFF, 0x00, 0x60],
        wram: false,
        d: 0,
        values: [1, 1, 2, 0, 3, 1, 4, 0],
    },
    Sa1Wait {
        what: "a word, from WRAM",
        // REP #$20; LDA $3001; BEQ; RTS.
        code: &[0xC2, 0x20, 0xAD, 0x01, 0x30, 0xF0, 0xFB, 0x60],
        wram: true,
        d: 0,
        values: [1, 1, 2, 0, 0, 3, 4, 4],
    },
    Sa1Wait {
        what: "one of two bytes, from ROM",
        // LDA $3001; BNE; LDA $3002; BEQ back to the first LDA; REP #$20; AND #$00FF; XBA; RTS; and
        // for the first byte, REP #$20; AND #$00FF; RTS.
        code: &[
            0xAD, 0x01, 0x30, 0xD0, 0x0C, 0xAD, 0x02, 0x30, 0xF0, 0xF6, 0xC2, 0x20, 0x29, 0xFF, 0x00, 0xEB, 0x60, 0xC2,
            0x20, 0x29, 0xFF, 0x00, 0x60,
        ],
        wram: false,
        d: 0,
        values: [1, 1, 2, 0, 0, 3, 4, 4],
    },
    Sa1Wait {
        what: "one of two bytes in the direct page, from WRAM",
        // The same with LDA $01 and LDA $02.
        code: &[
            0xA5, 0x01, 0xD0, 0x0B, 0xA5, 0x02, 0xF0, 0xF8, 0xC2, 0x20, 0x29, 0xFF, 0x00, 0xEB, 0x60, 0xC2, 0x20, 0x29,
            0xFF, 0x00, 0x60,
        ],
        wram: true,
        d: 0x3000,
        values: [1, 1, 2, 0, 0, 3, 4, 4],
    },
];

/// A 2 MiB SA-1 cartridge whose S-CPU sets a command in I-RAM over and over and waits for the
/// SA-1's answer in the loop of `wait`, adding up what it has seen in WRAM at $0010 and counting
/// the rounds at $0012. The SA-1 waits for the command, clears it, counts down twice, from two
/// numbers that change from round to round, and sets both bytes of the answer at once: at any
/// moment of the loop's iteration, among them those between two of its reads. With `irq`, it
/// interrupts the S-CPU between its counts; the handler counts at $0014 and adds up at $0016
/// where the S-CPU was, which tells the instruction after which it took the interrupt. With
/// `hdma`, two channels run HDMA from tables in ROM in the picture's lines: one writes $210D
/// twice in every line, from its table, and one $2132 in every fifth, from an indirect address.
fn sa1_waits_program(wait: &Sa1Wait, irq: bool, hdma: bool) -> Cartridge {
    let mut cpu = vec![
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, 0xE2, 0x20, // REP #$10; SEP #$20
        0xA2, 0xFF, 0x1F, 0x9A, // LDX #$1FFF; TXS
        // The SA-1's reset vector: $C000; release it.
        0xA9, 0x00, 0x8D, 0x03, 0x22, 0xA9, 0xC0, 0x8D, 0x04, 0x22, // CRV
        0x9C, 0x00, 0x22, // STZ $2200
    ];
    if irq {
        cpu.extend([0xA9, 0x80, 0x8D, 0x01, 0x22, 0x58]); // LDA #$80; STA $2201; CLI
    }
    if hdma {
        // The tables at $A000 and $A800, the data of the second at $B000.
        let registers = [
            [0x02, 0x10, 0x0D, 0x11, 0x00, 0x12, 0xA0, 0x13, 0x00, 0x14],
            [0x40, 0x20, 0x32, 0x21, 0x00, 0x22, 0xA8, 0x23, 0x00, 0x24],
        ];
        for [value, register] in registers.as_flattened().as_chunks().0 {
            cpu.extend([0xA9, *value, 0x8D, *register, 0x43]); // LDA #value; STA $43xx
        }
        cpu.extend([0x9C, 0x27, 0x43]); // STZ $4327
        cpu.extend([0xA9, 0x06, 0x8D, 0x0C, 0x42]); // LDA #$06; STA $420C
    }
    if wait.wram {
        for (i, &byte) in wait.code.iter().enumerate() {
            cpu.extend([0xA9, byte, 0x8D, i as u8, 0x02]); // LDA #byte; STA $0200+i
        }
    }
    let [d_lo, d_hi] = wait.d.to_le_bytes();
    cpu.extend([0xF4, d_lo, d_hi, 0x2B]); // PEA d; PLD
    let at = if wait.wram { 0x0200u16 } else { 0x9000 };
    let round = 0x8000 + cpu.len() as u16;
    let ([at_lo, at_hi], [lo, hi]) = (at.to_le_bytes(), round.to_le_bytes());
    cpu.extend([
        0x9C, 0x01, 0x30, 0x9C, 0x02, 0x30, // STZ $3001; STZ $3002
        0xA9, 0x01, 0x8D, 0x00, 0x30, // LDA #$01; STA $3000
        0x20, at_lo, at_hi, // JSR
        0x18, 0x6D, 0x10, 0x00, 0x8D, 0x10, 0x00, // CLC; ADC $0010; STA $0010
        0xEE, 0x12, 0x00, // INC $0012
        0xE2, 0x20, 0x4C, lo, hi, // SEP #$20; JMP round
    ]);
    let handler: &[u8] = &[
        0xC2, 0x20, 0x48, // REP #$20; PHA
        0xA3, 0x04, 0x18, 0x6D, 0x16, 0x00, 0x8D, 0x16, 0x00, // LDA $04,S; CLC; ADC $0016; STA $0016
        0xEE, 0x14, 0x00, // INC $0014
        0xE2, 0x20, 0xA9, 0x80, 0x8D, 0x02, 0x22, // SEP #$20; LDA #$80; STA $2202
        0xC2, 0x20, 0x68, 0x40, // REP #$20; PLA; RTI
    ];
    let mut sa1 = vec![
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, 0xE2, 0x20, // REP #$10; SEP #$20
        0xA2, 0xFF, 0x07, 0x9A, // LDX #$07FF; TXS
        // loop ($C00B), with the direct page at I-RAM's start:
        0xA5, 0x00, 0xF0, 0xFC, // LDA $00; BEQ loop
        0x64, 0x00, // STZ $00
        0xE6, 0x04, // INC $04
        0xA6, 0x04, 0xE8, 0xCA, 0xD0, 0xFD, // LDX $04 (and $05, 0); INX; DEX; BNE
    ];
    sa1.extend(if irq { [0xA9, 0x80, 0x8D, 0x09, 0x22] } else { [0xEA; 5] }); // LDA #$80; STA $2209
    sa1.extend([
        0xE6, 0x06, 0xE6, 0x06, 0xE6, 0x06, // INC $06 three times
        0xA6, 0x06, 0xE8, 0xCA, 0xD0, 0xFD, // LDX $06; INX; DEX; BNE
        0xA5, 0x04, 0x29, 0x03, 0x0A, 0xC2, 0x20, // LDA $04; AND #$03; ASL; REP #$20
        0x29, 0x06, 0x00, 0xAA, // AND #$0006; TAX
        0xBD, 0x00, 0xC1, 0x85, 0x01, // LDA $C100,X; STA $01 (and $02)
        0xE2, 0x20, 0x80, 0xCD, // SEP #$20; BRA loop
    ]);
    // 127 lines and 97 with two bytes each, and five lines at a time with an address.
    let scroll: Vec<u8> = [127u8, 97]
        .iter()
        .flat_map(|&n| std::iter::once(0x80 | n).chain((0..2 * n).map(|i| i.wrapping_mul(37))))
        .collect();
    let colors: Vec<u8> = (0..44u8).flat_map(|i| [5, i, 0xB0]).collect();
    let data: Vec<u8> = (0..44u8).map(|i| (0x20 << (i % 3)) | (i % 32)).collect();
    let mut rom = vec![0u8; 0x20_0000];
    let parts = [
        (0, &cpu[..]),
        (0x1000, wait.code),
        (0x1800, handler),
        (0x2000, &scroll),
        (0x2800, &colors),
        (0x3000, &data),
        (0x4000, &sa1),
        (0x4100, &wait.values),
    ];
    for (at, bytes) in parts {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT SA-1 WAITS ");
    rom[h + 0x15] = 0x23;
    rom[h + 0x16] = 0x34;
    rom[h + 0x17] = 0x0B;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2E..h + 0x30].copy_from_slice(&0x9800u16.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

/// Where the S-CPU waits for bytes of I-RAM, the JIT goes past the iterations up to the end of
/// the instruction that finds one changed, or in which the SA-1's IRQ comes, through its periodic
/// events and the HDMA of the lines: the S-CPU sees each byte as of its own read, though the
/// SA-1 sets two between two reads, and takes the interrupt after the same instruction.
#[test]
fn polling_loops_of_i_ram_end_in_the_instruction_that_sees_the_sa1() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let with = |w| [(w, false, false), (w, true, false), (w, false, true), (w, true, true)];
    let mut interpreted = [0; 2];
    for (wait, irq, hdma) in SA1_WAITS.iter().flat_map(with) {
        let what = [wait.what, if irq { ", with IRQs" } else { "" }, if hdma { ", through HDMA" } else { "" }].concat();
        let cart = sa1_waits_program(wait, irq, hdma);
        let mut interp = Snes::new(&cart, None).unwrap();
        let mut jitted = Snes::new(&cart, None).unwrap();
        let mut jit = Jit::new(LINKED).unwrap();
        let frames = 40;
        for frame in 0..frames {
            interp.run_frame();
            jit.run_frame(&mut jitted);
            assert!(
                interp.save_state() == jitted.save_state(),
                "{what}, frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
                interp.cpu,
                interp.bus.clock,
                jitted.cpu,
                jitted.bus.clock
            );
        }
        let count = |a| u16::from_le_bytes([jitted.bus.peek(a), jitted.bus.peek(a + 1)]);
        let (rounds, irqs) = (count(0x7E_0012), count(0x7E_0014));
        assert!(rounds > 2000, "{what}: {rounds} rounds");
        assert!(irqs >= if irq { rounds } else { 0 }, "{what}: {irqs} interrupts in {rounds} rounds");
        // Most of the waits' instructions, some 10,000 a frame.
        let s = jit.stats();
        assert!(s.skipped > 5000 * frames, "{what}: {s:?}");
        // HDMA has it interpret hardly more.
        let without = &mut interpreted[usize::from(irq)];
        if hdma {
            assert!(s.interpreted < *without * 6 / 5, "{what}: {} interpreted, {without} without", s.interpreted);
        } else {
            *without = s.interpreted;
        }
        // Block by block.
        let mut jit = Jit::new(UNLINKED).unwrap();
        for frame in 0..4 {
            if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
                panic!("{what}, frame {frame}: {detail}");
            }
        }
        assert!(jit.stats().skipped > 0);
    }
}

/// A 128 KiB Super FX cartridge whose S-CPU starts the GSU and waits for it to stop in
/// polling loops of SFR, mostly from WRAM (where games run them while the GSU has ROM), as
/// NMIs come: by a 16-bit BIT with A holding GO, which reads $3031 too and clears IRQ (as
/// Yoshi's Island does), from WRAM and from ROM; and by others that the JIT does not skip: a
/// 16-bit LDA and AND, which would load the flags into A, BIT of a byte, whose V copies R,
/// and a 16-bit BIT with A holding ALT1 too. The GSU counts R1 down from what the S-CPU sets
/// by the round it counts at $0010, with arithmetic, ALT1 and B on the way, which change the
/// other bits of SFR as it runs.
fn gsu_polling_program() -> Cartridge {
    const BNE: u8 = 0xD0;
    // R1 from $0200 to $05FF; R15 = $8000, which starts the GSU.
    let start = |c: &mut Code| {
        c.op(&[0xA5, 0x10, 0x8D, 0x02, 0x30]); // LDA $10; STA $3002
        c.op(&[0x29, 0x03, 0x1A, 0x1A, 0x8D, 0x03, 0x30]); // AND #$03; INC; INC; STA $3003
        c.op(&[0x9C, 0x1E, 0x30, 0xA9, 0x80, 0x8D, 0x1F, 0x30]); // STZ $301E; LDA #$80; STA $301F
    };
    let bit_with = |c: &mut Code, a: u16| {
        c.op(&[0xC2, 0x20, 0xA9, a as u8, (a >> 8) as u8]); // REP #$20; LDA #a
        c.poll(&[&[0x2C, 0x30, 0x30]], BNE);
        c.op(&[0xE2, 0x20]);
    };
    // The waits, at $0100 of WRAM: the NMI handler where the S-CPU fetches its vector while
    // the GSU has ROM, $0108, which counts NMIs at $0012; then from $0111, the routine.
    let mut w = Code(Vec::new());
    w.op(&[0x80, 0x0F, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA, 0xEA]); // BRA $0111
    w.op(&[0x48, 0xAD, 0x10, 0x42, 0x68, 0xEE, 0x12, 0x00, 0x40]); // PHA; LDA $4210; PLA; INC $0012; RTI
    start(&mut w);
    bit_with(&mut w, 0x0020);
    start(&mut w);
    w.op(&[0xC2, 0x20]);
    w.poll(&[&[0xAF, 0x30, 0x30, 0x00], &[0x29, 0x20, 0x00]], BNE);
    w.op(&[0xE2, 0x20]);
    start(&mut w);
    w.op(&[0xA9, 0x20]);
    w.poll(&[&[0x2C, 0x30, 0x30]], BNE);
    start(&mut w);
    bit_with(&mut w, 0x0120);
    w.op(&[0x60]); // RTS
    let mut c = Code(Vec::new());
    // Native mode, 8-bit A, 16-bit X and Y, the stack at $1FFF; the counts cleared, the waits
    // copied from $9000.
    c.op(&[0x78, 0x18, 0xFB, 0xC2, 0x10, 0xE2, 0x20, 0xA2, 0xFF, 0x1F, 0x9A, 0x64, 0x10, 0x64, 0x12]);
    let n = w.0.len() as u16 - 1;
    c.op(&[0xA2, n as u8, (n >> 8) as u8]); // LDX #n
    let copy = c.here();
    c.op(&[0xBD, 0x00, 0x90, 0x9D, 0x00, 0x01, 0xCA]); // LDA $9000,X; STA $0100,X; DEX
    c.branch(0x10, copy);
    // The GSU's code in bank $01, ROM and RAM given to it; NMI on.
    c.op(&[0xA9, 0x01, 0x8D, 0x34, 0x30, 0xA9, 0x18, 0x8D, 0x3A, 0x30, 0xA9, 0x80, 0x8D, 0x00, 0x42]);
    let main = c.here();
    c.op(&[0x20, 0x00, 0x01]); // JSR $0100
    start(&mut c);
    bit_with(&mut c, 0x0020);
    c.op(&[0xE6, 0x10]); // INC $10
    c.branch(0x80, main);
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    rom[0x1000..0x1000 + w.0.len()].copy_from_slice(&w.0);
    rom[0x8000..0x800A].copy_from_slice(&[
        0x22, 0x51, // WITH R2; ADD R1
        0x3D, 0x51, // ALT1; ADC R1
        0xE1, // DEC R1
        0x08, 0xF9, 0x01, // BNE back to the WITH; NOP
        0x00, 0x01, // STOP; NOP
    ]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT GSU POLL   ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x16] = 0x13;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2A..h + 0x2C].copy_from_slice(&0x0108u16.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

/// The S-CPU waits for the GSU in polling loops of SFR by a 16-bit BIT, which the JIT skips,
/// running the GSU ahead, and in some that it does not skip.
#[test]
fn polling_loops_of_the_gsus_sfr_run_alike_on_both_engines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = gsu_polling_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    let frames = 12;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    let (rounds, nmis) = (jitted.bus.peek(0x7E_0010), jitted.bus.peek(0x7E_0012));
    assert!(rounds >= 12 && nmis >= 10, "the program went around {rounds} times, with {nmis} NMIs");
    // Unskipped, the loops of BIT would make some 2000 iterations a frame.
    let s = jit.stats();
    assert!(s.skipped > 2000 * frames, "{s:?}");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..4 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
    assert!(jit.stats().skipped > 0);
}

/// A 128 KiB Super FX cartridge whose S-CPU, from WRAM with its IRQ enabled, has the GSU
/// count R1 down from 8 to 255 by the round it counts at $0010, as [`gsu_polling_program`]'s
/// does, twice a round, and waits for it to stop in polling loops of SFR that the JIT skips,
/// running the GSU ahead, and that the stops end at moments of every kind: an 8-bit LDA and
/// AND, which load the flags into A before keeping GO alone (as Star Fox does), and a 16-bit
/// BIT, which leaves SFR's high byte on the bus. The GSU's IRQ, which it requests as it stops
/// and the bus has it catch up for periodically, interrupts the loops where it comes before
/// they read SFR's high byte, which clears it; the handler counts in X and folds A into $0014.
/// With `hdma`, two channels run HDMA from tables in WRAM in every line, as in Star Fox: one
/// direct, to BG1HOFS, the other indirect, to the window's positions, with repeated lines and
/// counts of every kind.
fn gsu_irq_polling_program(hdma: bool) -> Cartridge {
    const BNE: u8 = 0xD0;
    // R1 = $10 | 8; R15 = $8000, which starts the GSU.
    let start = |c: &mut Code| {
        c.op(&[0xA5, 0x10, 0x09, 0x08, 0x8D, 0x02, 0x30]); // LDA $10; ORA #$08; STA $3002
        c.op(&[0x9C, 0x03, 0x30, 0x9C, 0x1E, 0x30, 0xA9, 0x80, 0x8D, 0x1F, 0x30]); // STZ $3003; STZ $301E; LDA #$80; STA $301F
    };
    // At $0100 of WRAM, BRA over the IRQ handler at $010C, where the S-CPU fetches its vector
    // whether the GSU has ROM or not; then the rounds.
    let handler = [0x48, 0x45, 0x14, 0x85, 0x14, 0xE8, 0xAD, 0x31, 0x30, 0x68, 0x40]; // PHA; EOR $14; STA $14; INX; LDA $3031; PLA; RTI
    let main = 0x010C + handler.len() as u16;
    let mut w = Code(vec![0x80, (main - 0x0102) as u8]);
    w.0.resize(0x0C, 0xEA);
    w.op(&handler);
    start(&mut w);
    w.poll(&[&[0xAD, 0x30, 0x30], &[0x29, 0x20]], BNE); // LDA $3030; AND #$20
    start(&mut w);
    w.op(&[0xC2, 0x20, 0xA9, 0x20, 0x00]); // REP #$20; LDA #$0020
    w.poll(&[&[0x2C, 0x30, 0x30]], BNE); // BIT $3030
    w.op(&[0xE6, 0x10, 0xE2, 0x20, 0x4C, main as u8, (main >> 8) as u8]); // INC $10 (16-bit); SEP #$20; JMP main
    // The HDMA tables at $0400 of WRAM, copied with the rounds: channel 1's, direct, two
    // bytes a line; at $0420, channel 2's, indirect, whose data is at $0440 and $0450.
    let mut tables = vec![0u8; 0x70];
    tables[..20].copy_from_slice(&[
        0x05, 0x10, 0x00, 0x83, 0x11, 0x00, 0x12, 0x00, 0x13, 0x00, 0x7F, 0x14, 0x00, 0x7F, 0x15, 0x00, 0x40, 0x16,
        0x00, 0x00,
    ]);
    tables[0x20..0x2D].copy_from_slice(&[0x20, 0x40, 0x04, 0x90, 0x50, 0x04, 0x7F, 0x40, 0x04, 0x7F, 0x44, 0x04, 0x00]);
    for (i, b) in tables[0x40..].iter_mut().enumerate() {
        *b = (i * 7) as u8;
    }
    let mut c = Code(Vec::new());
    // Native mode, 8-bit A, 16-bit X and Y, the stack at $1FFF; the rounds copied from $9000,
    // X and the counts cleared; the GSU's code in bank $01, ROM and RAM given to it.
    c.op(&[0x78, 0x18, 0xFB, 0xC2, 0x10, 0xE2, 0x20, 0xA2, 0xFF, 0x1F, 0x9A]);
    let n = if hdma { 0x0300 + tables.len() as u16 } else { w.0.len() as u16 } - 1;
    c.op(&[0xA2, n as u8, (n >> 8) as u8]); // LDX #n
    let copy = c.here();
    c.op(&[0xBD, 0x00, 0x90, 0x9D, 0x00, 0x01, 0xCA]); // LDA $9000,X; STA $0100,X; DEX
    c.branch(0x10, copy);
    c.op(&[0xA2, 0x00, 0x00, 0x64, 0x10, 0x64, 0x11, 0x64, 0x14, 0x64, 0x15]); // LDX #0; STZ $10-$11, $14-$15
    c.op(&[0xA9, 0x01, 0x8D, 0x34, 0x30, 0xA9, 0x18, 0x8D, 0x3A, 0x30]);
    if hdma {
        // Channel 1: mode 2 to $210D from $00:0400; channel 2: indirect, mode 1 to $2126
        // from $00:0420, its data in bank $00. HDMA on for both.
        c.op(&[0xA9, 0x02, 0x8D, 0x10, 0x43, 0xA9, 0x0D, 0x8D, 0x11, 0x43]);
        c.op(&[0x9C, 0x12, 0x43, 0xA9, 0x04, 0x8D, 0x13, 0x43, 0x9C, 0x14, 0x43]);
        c.op(&[0xA9, 0x41, 0x8D, 0x20, 0x43, 0xA9, 0x26, 0x8D, 0x21, 0x43]);
        c.op(&[0xA9, 0x20, 0x8D, 0x22, 0x43, 0xA9, 0x04, 0x8D, 0x23, 0x43, 0x9C, 0x24, 0x43, 0x9C, 0x27, 0x43]);
        c.op(&[0xA9, 0x06, 0x8D, 0x0C, 0x42]);
    }
    c.op(&[0x58, 0x4C, 0x00, 0x01]); // CLI; JMP $0100
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    rom[0x1000..0x1000 + w.0.len()].copy_from_slice(&w.0);
    if hdma {
        rom[0x1300..0x1300 + tables.len()].copy_from_slice(&tables);
    }
    rom[0x8000..0x800A].copy_from_slice(&[
        0x22, 0x51, // WITH R2; ADD R1
        0x3D, 0x51, // ALT1; ADC R1
        0xE1, // DEC R1
        0x08, 0xF9, 0x01, // BNE back to the WITH; NOP
        0x00, 0x01, // STOP; NOP
    ]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT GSU IRQ    ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x16] = 0x13;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2E..h + 0x30].copy_from_slice(&0x010Cu16.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

/// The S-CPU waits for short runs of the GSU, its IRQ enabled, in polling loops of SFR that
/// the JIT skips, running the GSU ahead through the events that the loops go past: the
/// iteration that the interpreter runs after them reads SFR as the GSU has it at that read,
/// also where the GSU stops before the end of the iteration, compared after each instruction.
#[test]
fn polling_loops_of_sfr_see_the_gsu_as_of_their_reads() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = gsu_irq_polling_program(false);
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(UNLINKED).unwrap();
    let frames = 16;
    for frame in 0..frames {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
    assert!(interp.save_state() == jitted.save_state(), "the consoles differ after their frames");
    let rounds = u16::from_le_bytes([jitted.bus.peek(0x7E_0010), jitted.bus.peek(0x7E_0011)]);
    let irqs = jitted.cpu.x;
    // The IRQ comes at every stop that the 8-bit loop waits for; the 16-bit BIT, which reads
    // $3031, mostly clears it first.
    assert!(rounds >= 200 && irqs >= rounds, "the program went around {rounds} times, with {irqs} IRQs");
    // The loops take some 15000 instructions a frame, most of them skipped.
    let s = jit.stats();
    assert!(s.skipped > 8000 * frames, "{s:?}");
}

/// As [`polling_loops_of_sfr_see_the_gsu_as_of_their_reads`], with HDMA in every line, which
/// the JIT goes through as it skips the loops: each iteration that meets it takes the cycles
/// that HDMA takes from the S-CPU where the bus would run it, and the next reads SFR as the
/// GSU has it then.
#[test]
fn polling_loops_of_sfr_go_through_hdma_as_the_bus_runs_it() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = gsu_irq_polling_program(true);
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(UNLINKED).unwrap();
    let frames = 16;
    for frame in 0..frames {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
    assert!(interp.save_state() == jitted.save_state(), "the consoles differ after their frames");
    let rounds = u16::from_le_bytes([jitted.bus.peek(0x7E_0010), jitted.bus.peek(0x7E_0011)]);
    assert!(rounds >= 200, "the program went around {rounds} times");
    // Unless the loops go through HDMA, the interpreter runs an iteration of them and more at
    // every line, some 2000 instructions a frame.
    let s = jit.stats();
    assert!(s.skipped > 8000 * frames && s.interpreted < 1500 * frames, "{s:?}");
}

/// A 128 KiB Cx4 cartridge whose S-CPU, with NMI on and HDMA in some lines, has the chip run a
/// program that counts R1 down from a number that the round, counted at $0010, sets in R0, and
/// waits for it in polling loops of its busy flag that the JIT skips, running the chip ahead:
/// an 8-bit LDA and AND from WRAM, as Mega Man X2 does, and from ROM; then by a BIT, which it
/// does not skip, as N copies the flag of the chip's bus; then for DMA and the loading of a
/// cache page. Every other round has the chip's IRQ on, which the S-CPU leaves masked, so that
/// the bus has the chip catch up as it comes. The NMI handler copies R1's low byte to $0014
/// and counts at $0012: it sees the chip as the loop's reads have left it.
fn cx4_polling_program() -> Cartridge {
    const BNE: u8 = 0xD0;
    const BVS: u8 = 0x70;
    // The wait from WRAM, at $0100.
    let mut w = Code(Vec::new());
    w.op(&[0x9C, 0x4F, 0x7F]); // STZ $7F4F: start
    w.poll(&[&[0xAF, 0x5E, 0x7F, 0x00], &[0x29, 0x40]], BNE); // LDA $00:7F5E; AND #$40
    w.op(&[0x60]); // RTS
    let mut c = Code(Vec::new());
    // Native mode, 8-bit A, 16-bit X and Y, the stack at $1FFF; the counts cleared, the wait
    // copied from $9800.
    c.op(&[0x78, 0x18, 0xFB, 0xC2, 0x10, 0xE2, 0x20, 0xA2, 0xFF, 0x1F, 0x9A, 0x64, 0x10, 0x64, 0x12]);
    let n = w.0.len() as u16 - 1;
    c.op(&[0xA2, n as u8, (n >> 8) as u8]); // LDX #n
    let copy = c.here();
    c.op(&[0xBD, 0x00, 0x98, 0x9D, 0x00, 0x01, 0xCA]); // LDA $9800,X; STA $0100,X; DEX
    c.branch(0x10, copy);
    // The chip's program pages from $01:8000, page 0.
    c.op(&[0x9C, 0x49, 0x7F, 0xA9, 0x80, 0x8D, 0x4A, 0x7F, 0xA9, 0x01, 0x8D, 0x4B, 0x7F]);
    c.op(&[0x9C, 0x4D, 0x7F, 0x9C, 0x4E, 0x7F]);
    // HDMA channel 0 from the table at $00:9000 to $2132; NMI on.
    c.op(&[0x9C, 0x00, 0x43, 0xA9, 0x32, 0x8D, 0x01, 0x43, 0xA2, 0x00, 0x90, 0x8E, 0x02, 0x43]);
    c.op(&[0x9C, 0x04, 0x43, 0xA9, 0x01, 0x8D, 0x0C, 0x42, 0xA9, 0x80, 0x8D, 0x00, 0x42]);
    let main = c.here();
    // R0 = $0480 plus $100 times the round modulo 32; the IRQ off, its line inactive, then on
    // in odd rounds.
    c.op(&[0xA9, 0x80, 0x8D, 0x80, 0x7F, 0xA5, 0x10, 0x29, 0x1F, 0x18, 0x69, 0x04, 0x8D, 0x81, 0x7F]);
    c.op(&[0x9C, 0x82, 0x7F, 0xA9, 0x01, 0x8D, 0x51, 0x7F, 0xA5, 0x10, 0x29, 0x01, 0x49, 0x01, 0x8D, 0x51, 0x7F]);
    c.op(&[0x20, 0x00, 0x01]); // JSR $0100
    c.op(&[0x9C, 0x4F, 0x7F]);
    c.poll(&[&[0xAD, 0x5E, 0x7F], &[0x29, 0x40]], BNE); // LDA $7F5E; AND #$40
    c.op(&[0x9C, 0x4F, 0x7F]);
    c.poll(&[&[0x2C, 0x5E, 0x7F]], BVS); // BIT $7F5E
    // DMA of 512 bytes from $01:8000 to the chip's RAM at $6000.
    c.op(&[0x9C, 0x40, 0x7F, 0xA9, 0x80, 0x8D, 0x41, 0x7F, 0xA9, 0x01, 0x8D, 0x42, 0x7F]);
    c.op(&[0x9C, 0x43, 0x7F, 0xA9, 0x02, 0x8D, 0x44, 0x7F, 0x9C, 0x45, 0x7F, 0xA9, 0x60, 0x8D, 0x46, 0x7F]);
    c.op(&[0x9C, 0x47, 0x7F]);
    c.poll(&[&[0xAD, 0x5E, 0x7F], &[0x29, 0x40]], BNE);
    // Cache page 0 loaded with page 0.
    c.op(&[0x9C, 0x48, 0x7F]);
    c.poll(&[&[0xAD, 0x5E, 0x7F], &[0x29, 0x40]], BNE);
    c.op(&[0xE6, 0x10]); // INC $10
    c.op(&[0x4C, main as u8, (main >> 8) as u8]); // JMP main
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    // The HDMA table; the NMI handler.
    rom[0x1000..0x1007].copy_from_slice(&[0x10, 0x3F, 0x20, 0x1F, 0x01, 0x5F, 0x00]);
    rom[0x1100..0x110D].copy_from_slice(&[
        0x48, 0xAD, 0x10, 0x42, // PHA; LDA $4210
        0xAD, 0x83, 0x7F, 0x85, 0x14, // LDA $7F83; STA $14
        0xE6, 0x12, 0x68, 0x40, // INC $12; PLA; RTI
    ]);
    rom[0x1800..0x1800 + w.0.len()].copy_from_slice(&w.0);
    // The chip's program: A = R0, then A - 1 into R1 until it is 0, 6 cycles a time.
    let program: [u16; 6] = [0x6060, 0x9401, 0xE061, 0x2601, 0x0801, 0xFC00];
    for (i, word) in program.iter().enumerate() {
        rom[0x8000 + 2 * i..0x8002 + 2 * i].copy_from_slice(&word.to_le_bytes());
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT CX4 POLL   ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x16] = 0xF3;
    rom[h + 0x17] = 0x07;
    rom[h - 1] = 0x10;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2A..h + 0x2C].copy_from_slice(&0x9100u16.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

/// The S-CPU waits for the Cx4 in polling loops of its busy flag, which the JIT skips, running
/// the chip ahead, and in one that it does not skip.
#[test]
fn polling_loops_of_the_cx4s_busy_flag_run_alike_on_both_engines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = cx4_polling_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    let frames = 12;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {}\n  JIT:         {:?} clock {}",
            interp.cpu,
            interp.bus.clock,
            jitted.cpu,
            jitted.bus.clock
        );
    }
    let (rounds, nmis) = (jitted.bus.peek(0x7E_0010), jitted.bus.peek(0x7E_0012));
    assert!(rounds >= 32 && nmis >= 11, "the program went around {rounds} times, with {nmis} NMIs");
    // Unskipped, the loops of LDA would take the interpreter some 9000 instructions a frame.
    let s = jit.stats();
    assert!(s.skipped > 6000 * frames, "{s:?}");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..4 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
    assert!(jit.stats().skipped > 0);
}

/// A LoROM DSP-1 board of 128 KiB (DR at $30:8000, SR at $30:C000). The S-CPU, in a loop of
/// compiled code whose accesses to the chip go to the interpreter, hands the firmware a word
/// that changes every time and reads back two, waiting for RQM before each transfer. The
/// firmware adds the words it takes in its accumulator A, overflowing now and then, and hands
/// back the sum and SGN.
fn dsp1_program() -> Cartridge {
    let wait: &[u8] = &[
        0xAF, 0x00, 0xC0, 0x30, // LDA $30:C000
        0x10, 0xFA, // BPL wait
    ];
    let body = [
        wait,
        &[
            0xC2, 0x20, // REP #$20
            0xA5, 0x10, // LDA $10
            0x18, 0x69, 0x57, 0x13, // CLC; ADC #$1357
            0x85, 0x10, // STA $10
            0x8F, 0x00, 0x80, 0x30, // STA $30:8000
            0xE2, 0x20, // SEP #$20
        ],
        wait,
        &[
            0xC2, 0x20, // REP #$20
            0xAF, 0x00, 0x80, 0x30, // LDA $30:8000
            0x85, 0x12, // STA $12
            0xE2, 0x20, // SEP #$20
        ],
        wait,
        &[
            0xC2, 0x20, // REP #$20
            0xAF, 0x00, 0x80, 0x30, // LDA $30:8000
            0x85, 0x14, // STA $14
            0xE2, 0x20, // SEP #$20
            0xE6, 0x16, // INC $16
        ],
    ]
    .concat();
    let mut code = vec![
        0x78, 0x18, 0xFB, // SEI; CLC; XCE
        0xC2, 0x10, 0xE2, 0x20, // REP #$10; SEP #$20
        0xA2, 0xFF, 0x1F, 0x9A, // LDX #$1FFF; TXS
        0x64, 0x10, 0x64, 0x11, 0x64, 0x16, // STZ $10; STZ $11; STZ $16
    ];
    code.extend_from_slice(&body);
    code.extend_from_slice(&[0x80, (-(body.len() as i8 + 2)) as u8]); // BRA to the loop's start
    let mut rom = vec![0u8; 0x2_0000];
    rom[..code.len()].copy_from_slice(&code);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT DSP-1      ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x16] = 0x03;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    let firmware = Firmware::new(
        &[
            mov(src::DR, dst::NON),
            jp(brch::JRQM, 1),
            op(alu::ADD, p::IDB, false, src::DRNF, dst::B),
            mov(src::A, dst::DR),
            jp(brch::JRQM, 4),
            mov(src::SGN, dst::DR),
            jp(brch::JRQM, 6),
            jp(brch::JMP, 0),
        ],
        &[],
    );
    let mut cart = Cartridge::from_bytes(&rom).unwrap();
    cart.dsp.as_mut().unwrap().firmware = Some((DspChip::Dsp1b, firmware));
    cart
}

#[test]
fn programs_with_a_dsp1_run_alike_on_both_engines() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = dsp1_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..6 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(
            interp.save_state() == jitted.save_state(),
            "frame {frame}: the consoles differ\n  interpreter: {:?} clock {} DSP {:?}\n  JIT:         {:?} clock {} DSP {:?}",
            interp.cpu,
            interp.bus.clock,
            interp.bus.upd77c25.as_deref().map(|d| (d.r.pc, d.r.cycles)),
            jitted.cpu,
            jitted.bus.clock,
            jitted.bus.upd77c25.as_deref().map(|d| (d.r.pc, d.r.cycles)),
        );
    }
    let rounds = jitted.bus.peek(0x7E_0016);
    assert!(rounds > 100, "{rounds} rounds");
    let dsp = jitted.bus.upd77c25.as_deref().unwrap();
    assert!(dsp.r.flags[0].ov1 || dsp.r.flags[0].s1, "the sum overflowed: {:?}", dsp.r.flags[0]);
    // Compiled code makes the accesses of the DSP-1.
    let s = jit.stats();
    assert!(s.dispatches > 0 && s.interpreted < 100, "{s:?}");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..2 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A 3 MiB SPC7110 cartridge whose program switches the data ROM's first window between its two
/// MiB and calls code in it: each holds a routine at $D0:1000 that returns another value.
fn spc7110_program() -> Cartridge {
    let mut rom = vec![0u8; 0x30_0000];
    let code: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI / CLC / XCE
        0xC2, 0x30, 0xA2, 0xFF, 0x1F, 0x9A, 0xE2, 0x20, // REP #$30 / LDX #$1FFF / TXS / SEP #$20
        // loop:
        0xA9, 0x00, 0x8D, 0x31, 0x48, // LDA #$00 / STA $4831
        0x22, 0x00, 0x10, 0xD0, // JSL $D01000
        0x8F, 0x10, 0x00, 0x7E, // STA $7E0010
        0xAF, 0x01, 0x10, 0xD0, // LDA $D01001
        0x8F, 0x12, 0x00, 0x7E, // STA $7E0012
        0xA9, 0x01, 0x8D, 0x31, 0x48, // LDA #$01 / STA $4831
        0x22, 0x00, 0x10, 0xD0, // JSL $D01000
        0x8F, 0x11, 0x00, 0x7E, // STA $7E0011
        // And with a jump through a pointer, PHK / PEA to the STA / JML [$0020]:
        0x9C, 0x20, 0x00, 0xA9, 0x10, 0x85, 0x21, 0xA9, 0xD0, 0x85, 0x22, // $D01000 to $20
        0x4B, 0xF4, 0x3E, 0x80, 0xDC, 0x20, 0x00, // $8038
        0x8F, 0x16, 0x00, 0x7E, // $803F: STA $7E0016
        0xA9, 0x00, 0x8D, 0x31, 0x48, // LDA #$00 / STA $4831
        0x4B, 0xF4, 0x4E, 0x80, 0xDC, 0x20, 0x00, // $8048
        0x8F, 0x15, 0x00, 0x7E, // $804F: STA $7E0015
        0xE6, 0x14, // INC $14
        0x80, 0xB4, // BRA loop
    ];
    rom[0x8000..0x8000 + code.len()].copy_from_slice(code);
    rom[0x10_1000..0x10_1003].copy_from_slice(&[0xA9, 0x11, 0x6B]); // LDA #$11 / RTL
    rom[0x20_1000..0x20_1003].copy_from_slice(&[0xA9, 0x22, 0x6B]); // LDA #$22 / RTL
    let h = 0xFFC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT SPC7110    ");
    rom[h + 0x15] = 0x3A;
    rom[h + 0x16] = 0xF5;
    rom[h + 0x17] = 0x0C;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn code_in_a_window_of_the_spc7110_follows_its_bank() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = spc7110_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..6 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
    }
    assert_eq!(jitted.bus.peek(0x7E_0010), 0x11, "the routine of the first MiB");
    assert_eq!(jitted.bus.peek(0x7E_0011), 0x22, "the routine of the second MiB");
    assert_eq!(jitted.bus.peek(0x7E_0012), 0x11, "data read through the window");
    assert_eq!([0x7E_0015, 0x7E_0016].map(|a| jitted.bus.peek(a)), [0x11, 0x22], "as a pointer leads there");
    assert!(jitted.bus.map_generation > 100, "the bank changed {} times", jitted.bus.map_generation);
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..2 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A 4 MiB cartridge with an S-DD1 whose program runs `body` over and over, with 8 bits of A and
/// 16 of X and Y. At $1000, the second and the third MiB have a routine that loads $11 or $22,
/// and at $2000 an HDMA table of a byte a line, the brightness: up to 7, or from 8 on.
fn sdd1_program(body: &[u8]) -> Cartridge {
    let mut rom = vec![0u8; 0x40_0000];
    let start: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI / CLC / XCE
        0xC2, 0x30, 0xA2, 0xFF, 0x1F, 0x9A, 0xE2, 0x20, // REP #$30 / LDX #$1FFF / TXS / SEP #$20
    ];
    let again = [0x4C, start.len() as u8, 0x80]; // JMP to the body
    let code = [start, body, &again].concat();
    rom[..code.len()].copy_from_slice(&code);
    rom[0x10_1000..0x10_1003].copy_from_slice(&[0xA9, 0x11, 0x6B]); // LDA #$11 / RTL
    rom[0x20_1000..0x20_1003].copy_from_slice(&[0xA9, 0x22, 0x6B]); // LDA #$22 / RTL
    for line in 0..224 {
        for (mib, brightness) in [(1, line & 7), (2, 8 | line & 7)] {
            let at = mib * 0x10_0000 + 0x2000 + 2 * line;
            rom[at..at + 2].copy_from_slice(&[1, brightness as u8]);
        }
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT S-DD1      ");
    rom[h + 0x15] = 0x32;
    rom[h + 0x16] = 0x45;
    rom[h + 0x17] = 0x0C;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

/// Run `cart` for some frames on both engines, which must do alike, and block by block for some
/// more; the console that ran on the JIT.
fn run_alike(cart: &Cartridge) -> Snes {
    let mut interp = Snes::new(cart, None).unwrap();
    let mut jitted = Snes::new(cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..6 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
    }
    assert!(jit.stats().dispatches > 500, "{:?}", jit.stats());
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..2 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
    jitted
}

/// The pages of the S-DD1's banks are mapped some time after the program switches them, which it
/// never sees: in what it reads and runs right after a switch, in both banks of a write of 16
/// bits, after a switch there and back, or long after one. Nor does HDMA, whose table is there.
#[test]
fn code_and_data_in_the_banks_of_the_s_dd1_follow_a_switch() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let jitted = run_alike(&sdd1_program(&[
        0x9C, 0x00, 0x43, 0x9C, 0x01, 0x43, 0x9C, 0x02, 0x43, // STZ $4300 / STZ $4301 / STZ $4302
        0xA9, 0x20, 0x8D, 0x03, 0x43, 0xA9, 0xE0, 0x8D, 0x04, 0x43, // the table: $E02000
        0xA9, 0x01, 0x8D, 0x0C, 0x42, // LDA #$01 / STA $420C
        0xC2, 0x20, 0xA9, 0x01, 0x02, 0x8D, 0x06, 0x48, 0xE2,
        0x20, // REP #$20 / LDA #$0201 / STA $4806 / SEP #$20
        0xAF, 0x01, 0x10, 0xF0, 0x8D, 0x10, 0x00, // LDA $F01001 / STA $0010
        0x22, 0x00, 0x10, 0xE0, 0x8D, 0x11, 0x00, // JSL $E01000 / STA $0011
        0xA9, 0x02, 0x8D, 0x06, 0x48, // LDA #$02 / STA $4806
        0x22, 0x00, 0x10, 0xE0, 0x8D, 0x12, 0x00, // JSL $E01000 / STA $0012
        0xA9, 0x01, 0x8D, 0x06, 0x48, // LDA #$01 / STA $4806
        0xA9, 0x02, 0x8D, 0x06, 0x48, // LDA #$02 / STA $4806
        0xAF, 0x01, 0x10, 0xE0, 0x8D, 0x13, 0x00, // LDA $E01001 / STA $0013
        0xA9, 0x01, 0x8D, 0x06, 0x48, // LDA #$01 / STA $4806
        0xA0, 0x40, 0x00, 0x88, 0xD0, 0xFD, // LDY #$0040 / DEY / BNE to the DEY
        0xAF, 0x01, 0x10, 0xE0, 0x8D, 0x14, 0x00, // LDA $E01001 / STA $0014
    ]));
    let read = [0x10, 0x11, 0x12, 0x13, 0x14].map(|a| jitted.bus.peek(0x7E_0000 | a));
    assert_eq!(read, [0x22, 0x11, 0x22, 0x22, 0x11]);
    assert!(jitted.bus.map_generation > 100, "mapped {} times", jitted.bus.map_generation);
}

#[test]
fn banks_of_the_s_dd1_that_are_soon_back_are_not_mapped() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let jitted = run_alike(&sdd1_program(&[
        0xA9, 0x01, 0x8D, 0x06, 0x48, // LDA #$01 / STA $4806
        0xEE, 0x10, 0x00, // INC $0010
        0xA9, 0x02, 0x8D, 0x06, 0x48, // LDA #$02 / STA $4806
        0xA0, 0x40, 0x00, 0x88, 0xD0, 0xFD, // LDY #$0040 / DEY / BNE to the DEY
        0xAF, 0x01, 0x10, 0xE0, 0x8D, 0x11, 0x00, // LDA $E01001 / STA $0011
    ]));
    assert_eq!(jitted.bus.peek(0x7E_0011), 0x22);
    assert_eq!(jitted.bus.map_generation, 0);
}

/// A 5 MiB ExHiROM cartridge with the S-RTC whose program sets the time as Dai Kaiju Monogatari
/// 2 does, from a table, and then reads $2800 over and over into $0100-$01FF.
fn srtc_program() -> Cartridge {
    let mut rom = vec![0u8; 0x50_0000];
    let code: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI / CLC / XCE
        0xA2, 0x00, // LDX #$00
        // set:
        0xBD, 0x00, 0x90, // LDA $9000,X
        0x8D, 0x01, 0x28, // STA $2801
        0xE8, 0xE0, 18, 0xD0, 0xF5, // INX / CPX #18 / BNE set
        0xA2, 0x00, // LDX #$00
        // loop:
        0xAD, 0x00, 0x28, // LDA $2800
        0x9D, 0x00, 0x01, // STA $0100,X
        0xE8, 0x80, 0xF7, // INX / BRA loop
    ];
    rom[0x40_8000..0x40_8000 + code.len()].copy_from_slice(code);
    // E 4 D E 0, 1996-12-31 23:59:58, D.
    let table = [0xE, 4, 0xD, 0xE, 0, 8, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9, 0xD];
    rom[0x40_9000..0x40_9000 + table.len()].copy_from_slice(&table);
    let h = 0x40_FFC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT S-RTC      ");
    rom[h + 0x15] = 0x35;
    rom[h + 0x16] = 0x55;
    rom[h + 0x17] = 0x0D;
    rom[h + 0x18] = 0x01;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn reads_of_the_s_rtc_go_on_alike() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = srtc_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..6 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
    }
    // The mark and the seconds and minutes, under the operand's high byte, $28.
    let reads: Vec<u8> = (0x100..0x200).map(|a| jitted.bus.peek(a)).collect();
    assert!(reads.windows(5).any(|w| w == [0x2F, 0x28, 0x25, 0x29, 0x25]), "{reads:02X?}");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..2 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A 2 MiB LoROM cartridge with the OBC1 whose program writes the 128 sprites' entries through
/// its ports over and over, a byte or two at a time, in each table in turn, reading bytes of
/// each back into WRAM; and counts its passes in two at the same address of WRAM, bank $7E as
/// its data bank.
fn obc1_program() -> Cartridge {
    let mut rom = vec![0u8; 0x20_0000];
    let code: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI / CLC / XCE
        0xE2, 0x30, // SEP #$30
        0x9C, 0xF5, 0x7F, // STZ $7FF5
        // start:
        0xA2, 0x00, // LDX #$00
        // loop:
        0x8E, 0xF6, 0x7F, // STX $7FF6
        0x8A, 0x8D, 0xF0, 0x7F, // TXA / STA $7FF0
        0x0A, 0x8D, 0xF1, 0x7F, // ASL A / STA $7FF1
        0x49, 0xFF, 0x8D, 0xF2, 0x7F, // EOR #$FF / STA $7FF2
        0x8D, 0xF4, 0x7F, // STA $7FF4
        0xAD, 0xF4, 0x7F, 0x9D, 0x00, 0x02, // LDA $7FF4 / STA $0200,X
        0xAD, 0xF1, 0x7F, 0x9D, 0x00, 0x03, // LDA $7FF1 / STA $0300,X
        // Of 16 bits: entry byte 3 and the high table's bits, then bytes 2 and 3.
        0xC2, 0x20, 0x8A, 0xEB, 0x09, 0x03, 0x00, // REP #$20 / TXA / XBA / ORA #$0003
        0x8D, 0xF3, 0x7F, // STA $7FF3
        0xAF, 0xF2, 0x7F, 0x80, 0xE2, 0x20, // LDA $807FF2 / SEP #$20
        0x9D, 0x00, 0x05, 0xEB, 0x9D, 0x00, 0x06, // STA $0500,X / XBA / STA $0600,X
        0xE8, 0x10, 0xC7, // INX / BPL loop
        0xEE, 0xF5, 0x7F, // INC $7FF5
        0x8B, 0xA9, 0x7E, 0x48, 0xAB, // PHB / LDA #$7E / PHA / PLB
        0xAD, 0xF5, 0x7F, 0x1A, 0x1A, 0x8D, 0xF5, 0x7F, // LDA $7FF5 / INC A / INC A / STA $7FF5
        0xAB, // PLB
        0x80, 0xB2, // BRA start
    ];
    rom[..code.len()].copy_from_slice(code);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT OBC1       ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x16] = 0x25;
    rom[h + 0x17] = 0x0B;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn programs_that_reach_the_obc1_s_ports_run_alike() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = obc1_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..4 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
    }
    let ys: Vec<u8> = (0x300..0x380).map(|a| jitted.bus.peek(a)).collect();
    assert_eq!(ys, (0..128).map(|i| (i * 2) as u8).collect::<Vec<_>>(), "Y read back from the ports");
    let bytes_2: Vec<u8> = (0x500..0x580).map(|a| jitted.bus.peek(a)).collect();
    assert_eq!(bytes_2, (0..128).map(|i| !(i * 2) as u8).collect::<Vec<_>>(), "byte 2, read with byte 3");
    assert!((0x600..0x680).all(|a| jitted.bus.peek(a) == 3), "byte 3");
    // Sprite 127's entry in both tables.
    for table in [0x7C00, 0x7800] {
        let entry: Vec<u8> = (0..4).map(|i| jitted.bus.peek(table + 127 * 4 + i)).collect();
        assert_eq!(entry, [127, 254, 1, 3], "at ${table:04X}");
        assert_eq!(jitted.bus.peek(table + 0x200 + 31) >> 6, 3, "its high bits");
    }
    let passes = jitted.bus.peek(0x7FF5);
    assert!(passes > 4, "{passes} passes");
    let counted = jitted.bus.peek(0x7E_7FF5).wrapping_sub(oksfc_core::arena::WRAM_POWER_ON);
    assert_eq!(counted, passes.wrapping_mul(2), "passes counted in WRAM");
    // Of the ports' accesses, the compiled code made all but INC's.
    let s = jit.stats();
    assert!(s.interpreted < u64::from(passes) * 4, "{passes} passes: {s:?}");
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..2 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
    // A watch of a port sees its accesses, at the moments they are made.
    for snes in [&mut interp, &mut jitted] {
        let mut watch = BusWatch::default();
        watch.add(0x7FF2, 0x7FF2, true, true);
        snes.bus.set_watch(Some(watch)).unwrap();
    }
    interp.run_frame();
    jit.run_frame(&mut jitted);
    let hit = |snes: &Snes| snes.bus.watch.as_ref().and_then(|w| w.hit);
    assert!(hit(&interp).is_some());
    assert_eq!(hit(&interp), hit(&jitted));
}

/// A program that has the controllers read automatically and waits for $213F's latch flag,
/// then keeps the counters and controller 2's high byte in WRAM, over and over.
fn scope_program() -> Cartridge {
    let mut rom = vec![0u8; 0x8_0000];
    let code: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI / CLC / XCE
        0xE2, 0x30, // SEP #$30
        0xA9, 0x01, 0x8D, 0x00, 0x42, // LDA #$01 / STA $4200
        0xA2, 0x00, // LDX #$00
        // wait:
        0xAD, 0x3F, 0x21, 0x29, 0x40, 0xF0, 0xF9, // LDA $213F / AND #$40 / BEQ wait
        0xAD, 0x3C, 0x21, 0x9D, 0x00, 0x02, // LDA $213C / STA $0200,X
        0xAD, 0x3D, 0x21, 0x9D, 0x00, 0x03, // LDA $213D / STA $0300,X
        0xAD, 0x1B, 0x42, 0x9D, 0x00, 0x04, // LDA $421B / STA $0400,X
        0xE8, 0x80, 0xE4, // INX / BRA wait
    ];
    rom[..code.len()].copy_from_slice(code);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT SCOPE      ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x09;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn latches_of_the_super_scope_come_alike() {
    use oksfc_core::scope::{ScopeInput, buttons};
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = scope_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    // Cursor held, the gun moving down and right a frame at a time.
    let input = |frame: u8| Some(ScopeInput { aim: Some((20 + frame, 40 + frame)), buttons: buttons::CURSOR });
    for frame in 0..6 {
        interp.set_scope(input(frame));
        jitted.set_scope(input(frame));
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
    }
    // Each latch, from the frame after the first read: dot X + 40 of line Y as the frame before
    // ended, as the gun aims where the frame's input set it, and Cursor with no Offscreen.
    let kept = |page: u32| (0..4).map(|i| jitted.bus.peek(page << 8 | i)).collect::<Vec<_>>();
    assert_eq!(kept(2), [61, 62, 63, 64], "H");
    assert_eq!(kept(3), [41, 42, 43, 44], "V");
    assert_eq!(kept(4), [0x40; 4]);
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..2 {
        interp.set_scope(input(6 + frame));
        jitted.set_scope(input(6 + frame));
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A loop in ROM whose block increments a register in its middle, which it leaves to the
/// interpreter: the run goes on after it in the block's own code.
fn increment_inside_a_block_program() -> Cartridge {
    let mut c = Code(Vec::new());
    // Native mode, 8-bit registers.
    c.op(&[0x78, 0x18, 0xFB]);
    let main = c.here();
    // INC $10 / INC $4212 / INC $11 / INC $12 / BRA main
    c.op(&[0xE6, 0x10, 0xEE, 0x12, 0x42, 0xE6, 0x11, 0xE6, 0x12]);
    c.branch(0x80, main);
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT INSIDE     ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn a_run_that_stops_inside_a_block_in_rom_goes_on_in_its_code() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = increment_inside_a_block_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..4 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
    }
    assert!(jit.stats().interpreted > 1000, "{:?}", jit.stats());
    let host = |pc: u32| jit.block_info(&jitted, pc).and_then(|b| b.host).expect("compiled");
    let (block, after) = (host(0x00_8003), host(0x00_8008));
    let span = |h: &oksfc_jit::HostCode| (h.addr, h.addr + h.bytes.len() as u64);
    let ((start, end), (rest, rest_end)) = (span(&block), span(&after));
    assert!(
        start < rest && rest_end == end,
        "the code after the increment, at {rest:X}-{rest_end:X}, is not the end of its block's, at {start:X}-{end:X}"
    );
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..2 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A loop in ROM of instructions that reach nothing but memory, at several speeds, while
/// NMIs, the timer's IRQs at line 100, the automatic controller read and HDMA in the first 64
/// lines come: compiled code runs through this HDMA and the other events of lines. Every 256 times round,
/// the loop turns HDMA on or off, overscan on or off and the timer's IRQ at line 100 or at its
/// dot 128, which change the events that compiled code may run through.
fn events_program() -> Cartridge {
    let mut c = Code(Vec::new());
    // Native mode, 8-bit A, 16-bit X and Y, the stack at $1F00.
    c.op(&[0x78, 0x18, 0xFB, 0xC2, 0x10, 0xE2, 0x20, 0xA2, 0x00, 0x1F, 0x9A]);
    // HDMA channel 0 from the table at $00:9000 to $2132; the timer at line 100, dot 128.
    c.op(&[0x9C, 0x00, 0x43, 0xA9, 0x32, 0x8D, 0x01, 0x43, 0xA2, 0x00, 0x90, 0x8E, 0x02, 0x43]);
    c.op(&[0x9C, 0x04, 0x43, 0xA9, 0x01, 0x8D, 0x0C, 0x42]);
    c.op(&[0xA9, 100, 0x8D, 0x09, 0x42, 0x9C, 0x0A, 0x42, 0xA9, 0x80, 0x8D, 0x07, 0x42, 0x9C, 0x08, 0x42]);
    // The counts at 0; the NMI, the timer's IRQ at VTIME and the controller read on; X from
    // 0, IRQs taken.
    c.op(&[0x64, 0x20, 0x64, 0x21, 0x64, 0x30]);
    c.op(&[0xA9, 0xA1, 0x8D, 0x00, 0x42, 0xA2, 0x00, 0x00, 0x58]);
    let main = c.here();
    // INC $10 / LDA $10 / LDA $7E1000,X / STA $0200,X / INX / INC $0300 / LDA $8000 / INC A /
    // STA $7E0400 / CPX #$0100 / BNE main
    c.op(&[0xE6, 0x10, 0xA5, 0x10, 0xBF, 0x00, 0x10, 0x7E, 0x9D, 0x00, 0x02, 0xE8]);
    c.op(&[0xEE, 0x00, 0x03, 0xAD, 0x00, 0x80, 0x1A, 0x8F, 0x00, 0x04, 0x7E, 0xE0, 0x00, 0x01]);
    c.branch(0xD0, main);
    // LDX #$0000 / INC $30 / LDA $30 / AND #$01 / STA $420C / LDA $30 / AND #$02 / ASL A /
    // STA $2133 / LDA $30 / AND #$01 / ASL A x4 / ORA #$A1 / STA $4200 / BRA main
    c.op(&[0xA2, 0x00, 0x00, 0xE6, 0x30, 0xA5, 0x30, 0x29, 0x01, 0x8D, 0x0C, 0x42]);
    c.op(&[0xA5, 0x30, 0x29, 0x02, 0x0A, 0x8D, 0x33, 0x21]);
    c.op(&[0xA5, 0x30, 0x29, 0x01, 0x0A, 0x0A, 0x0A, 0x0A, 0x09, 0xA1, 0x8D, 0x00, 0x42]);
    c.branch(0x80, main);
    // PHA / LDA $4210 or $4211 / INC $20 or $21 / PLA / RTI
    let nmi = c.here();
    c.op(&[0x48, 0xAD, 0x10, 0x42, 0xE6, 0x20, 0x68, 0x40]);
    let irq = c.here();
    c.op(&[0x48, 0xAD, 0x11, 0x42, 0xE6, 0x21, 0x68, 0x40]);
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    // The HDMA table: 32 lines twice, then the end.
    rom[0x1000..0x1005].copy_from_slice(&[0x20, 0x1F, 0x20, 0x0F, 0x00]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT EVENTS     ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2A..h + 0x2C].copy_from_slice(&nmi.to_le_bytes());
    rom[h + 0x2E..h + 0x30].copy_from_slice(&irq.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn compiled_code_runs_through_the_events_that_it_does_not_see_alike() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = events_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    let frames = 12;
    for frame in 0..frames {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
    }
    let (nmis, irqs, turns) = (interp.bus.peek(0x20), interp.bus.peek(0x21), interp.bus.peek(0x30));
    assert!(nmis >= 10 && irqs >= 10 && turns >= 40, "{nmis} NMIs, {irqs} IRQs and {turns} turns");
    // The refresh and the start of each line, and the end of those of the picture without
    // HDMA: some 650 a frame.
    let s = jit.stats();
    assert!(s.passed > 500 * frames, "{s:?}");
    // Nor do its lines with HDMA, 32 a frame, have the interpreter run any instruction, nor the
    // loop's writes of registers.
    assert!(s.interpreted < 20 * frames, "{s:?}");
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..4 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}

/// A loop that changes, in half its instructions, the two bytes that HDMA writes to CGRAM in
/// each line, which so holds what it read in all of them: from the direct page, or from high
/// WRAM with `high`.
fn hdma_source_program(high: bool) -> Cartridge {
    let mut c = Code(Vec::new());
    // Native mode, 8-bit A, X and Y; HDMA channel 0 from the table at $00:9000, indirect, twice
    // to $2122.
    c.op(&[0x78, 0x18, 0xFB, 0xE2, 0x30, 0xA9, 0x42, 0x8D, 0x00, 0x43, 0xA9, 0x22, 0x8D, 0x01, 0x43]);
    c.op(&[0x9C, 0x02, 0x43, 0xA9, 0x90, 0x8D, 0x03, 0x43, 0x9C, 0x04, 0x43, 0xA9, 0x7E, 0x8D, 0x07, 0x43]);
    c.op(&[0xA9, 0x01, 0x8D, 0x0C, 0x42]);
    let main = c.here();
    // INC A / STA $7E4000 / NOP / STA $7E4001 or, in the direct page, INC $10 / INX / INC $11.
    if high {
        c.op(&[0x1A, 0x8F, 0x00, 0x40, 0x7E, 0xEA, 0x8F, 0x01, 0x40, 0x7E]);
    } else {
        c.op(&[0xE6, 0x10, 0xE8, 0xE6, 0x11]);
    }
    c.branch(0x80, main);
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    // A transfer in each of 224 lines, of the same two bytes.
    let [lo, hi] = if high { [0x00, 0x40] } else { [0x10, 0x00] };
    for line in rom[0x1000..].chunks_exact_mut(3).take(224) {
        line.copy_from_slice(&[0x01, lo, hi]);
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT HDMA SOURCE");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn hdma_reads_what_compiled_code_wrote_before_it() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    for high in [false, true] {
        let cart = hdma_source_program(high);
        let mut interp = Snes::new(&cart, None).unwrap();
        let mut jitted = Snes::new(&cart, None).unwrap();
        let mut jit = Jit::new(LINKED).unwrap();
        for frame in 0..6 {
            interp.run_frame();
            jit.run_frame(&mut jitted);
            assert!(interp.save_state() == jitted.save_state(), "high {high}, frame {frame}: the consoles differ");
        }
    }
}

/// A program that, with overscan on, waits for line 224 by the PPU's counters, runs code that
/// reaches nothing but memory past the line's refresh, turns overscan off, which starts vblank
/// at the line's end, and runs such code on past it.
fn overscan_program() -> Cartridge {
    let mut c = Code(Vec::new());
    // Native mode, 8-bit A, 16-bit X and Y, the stack at $1F00; the PPU's latch input high,
    // for $2137 to latch the counters; overscan on.
    c.op(&[0x78, 0x18, 0xFB, 0xC2, 0x10, 0xE2, 0x20, 0xA2, 0x00, 0x1F, 0x9A]);
    c.op(&[0xA9, 0xFF, 0x8D, 0x01, 0x42, 0xA9, 0x04, 0x8D, 0x33, 0x21]);
    let wait = c.here();
    // LDA $213F / LDA $2137 / LDA $213D / CMP #224 / BNE wait
    c.op(&[0xAD, 0x3F, 0x21, 0xAD, 0x37, 0x21, 0xAD, 0x3D, 0x21, 0xC9, 224]);
    c.branch(0xD0, wait);
    // LDX #6 / INC $10 / INC $11 / DEX / BNE back: past the refresh, some 770 master cycles.
    c.op(&[0xA2, 6, 0x00]);
    let delay = c.here();
    c.op(&[0xE6, 0x10, 0xE6, 0x11, 0xCA]);
    c.branch(0xD0, delay);
    // STZ $2133 / LDX #40 / INC $10 / INC $11 / DEX / BNE back: past the line's end.
    c.op(&[0x9C, 0x33, 0x21, 0xA2, 40, 0x00]);
    let past = c.here();
    c.op(&[0xE6, 0x10, 0xE6, 0x11, 0xCA]);
    c.branch(0xD0, past);
    // LDA #$04 / STA $2133 / BRA wait
    c.op(&[0xA9, 0x04, 0x8D, 0x33, 0x21]);
    c.branch(0x80, wait);
    let mut rom = vec![0u8; 0x2_0000];
    rom[..c.0.len()].copy_from_slice(&c.0);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC JIT OVERSCAN   ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

#[test]
fn compiled_code_stops_where_overscan_turned_off_starts_vblank() {
    if !Jit::supported() {
        eprintln!("skipping: no JIT on this platform");
        return;
    }
    let cart = overscan_program();
    let mut interp = Snes::new(&cart, None).unwrap();
    let mut jitted = Snes::new(&cart, None).unwrap();
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..6 {
        interp.run_frame();
        jit.run_frame(&mut jitted);
        assert!(interp.save_state() == jitted.save_state(), "frame {frame}: the consoles differ");
        // Each frame from the second ends at line 225, as overscan was turned off in 224.
        if frame > 0 {
            assert_eq!(interp.bus.v, 225, "frame {frame}");
        }
    }
    // Block by block.
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..3 {
        if let Err(detail) = lockstep::run_frame_compared(&mut interp, &mut jitted, &mut jit) {
            panic!("frame {frame}: {detail}");
        }
    }
}
