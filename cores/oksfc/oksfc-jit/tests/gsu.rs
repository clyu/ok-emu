//! The GSU's compiled code against its interpreter: programs run on two chips, one with each,
//! which must be alike (registers, caches, buffers, clock) with the same RAM after every run up
//! to a target, the targets falling anywhere in the programs. The programs are random bytes,
//! which reach every instruction, prefix and jump the code has, or code made of the forms that
//! games use: loops, branches over code, the ROM buffer, plotting, loads and stores. Both run
//! on the GSU-2 and the MC1, at both speeds and both of the multiplier's, from the cache
//! mostly, with ROM and RAM of sizes that are powers of two or not. Between runs the S-CPU
//! takes ROM or RAM away, stops the chip or starts it again, changes its speed, multiplier or
//! screen mode, and writes the cache. A difference is reported with the first instruction
//! after which the chips differ. Forms of loop that the compiled code once left to the
//! interpreter on every iteration have tests of their own.

use oksfc_core::gsu::{GSU2, Gsu, GsuEngine, MC1, Ran};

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

/// Registers that code may write as it pleases: not R12 and R13 (LOOP's) or R15.
const FREE: [u8; 13] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 14];

/// Code of the forms games use, from address `base`.
struct Gen<'a> {
    rng: &'a mut Rng,
    base: u16,
    code: Vec<u8>,
}

impl Gen<'_> {
    fn emit(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn free(&mut self) -> u8 {
        self.rng.pick(&FREE)
    }

    /// A prefix, often none.
    fn prefix(&mut self) {
        match self.rng.below(8) {
            0 => self.emit(&[0x3D]),
            1 => self.emit(&[0x3E]),
            2 => self.emit(&[0x3F]),
            3 => {
                let n = self.free();
                self.emit(&[0x10 | n]);
            }
            4 => {
                let n = self.rng.below(16) as u8;
                self.emit(&[0xB0 | n]);
            }
            5 => {
                let n = self.free();
                self.emit(&[0x20 | n]);
            }
            _ => {}
        }
    }

    /// A one-byte instruction that writes no register but the free ones, with its prefixes.
    fn simple(&mut self) {
        self.prefix();
        // FROM, TO and WITH from the prefix may make these MOVE, MOVES and the like.
        let ops: &[u8] =
            &[0x01, 0x03, 0x04, 0x4D, 0x4F, 0x70, 0x95, 0x96, 0x97, 0x9E, 0x9F, 0xC0, 0x4E, 0x4E, 0xEF, 0xEF, 0xDF];
        let op = match self.rng.below(10) {
            0..=3 => self.rng.pick(ops),
            4 => 0x50 | self.rng.below(16) as u8,
            5 => 0x60 | self.rng.below(16) as u8,
            6 => 0x71 + self.rng.below(15) as u8,
            7 => 0x80 | self.rng.below(16) as u8,
            8 => 0xC1 + self.rng.below(15) as u8,
            _ => {
                let n = self.free();
                if self.rng.below(2) == 0 { 0xD0 | n } else { 0xE0 | n }
            }
        };
        self.emit(&[op]);
    }

    fn iwt(&mut self, n: u8, v: u16) {
        let [lo, hi] = v.to_le_bytes();
        self.emit(&[0xF0 | n, lo, hi]);
    }

    /// A stretch of code.
    fn chunk(&mut self) {
        match self.rng.below(14) {
            0..=3 => {
                for _ in 0..self.rng.below(6) + 1 {
                    self.simple();
                }
            }
            4 => {
                let (n, v) = (self.free(), self.rng.next() as u16);
                self.iwt(n, v);
            }
            5 => {
                let (n, v) = (self.free(), self.rng.byte());
                self.emit(&[0xA0 | n, v]);
            }
            6 => {
                // A branch over a few instructions, one of them run after it.
                let skip = self.rng.below(5) as u8;
                let op = 0x05 + self.rng.below(11) as u8;
                self.emit(&[op, skip]);
                for _ in 0..=skip {
                    self.simple_byte();
                }
            }
            7 => {
                // A loop: R12 times, from after MOVE R13, R15.
                let n = self.rng.below(4) as u8 + 1;
                self.emit(&[0xAC, n, 0x2F, 0x1D]);
                for _ in 0..self.rng.below(5) + 1 {
                    self.simple();
                }
                self.emit(&[0x3C]);
                self.simple_byte();
            }
            8 => {
                // Loads and stores at an address in R1-R11 or an immediate one.
                let n = self.rng.below(11) as u8 + 1;
                let addr = self.rng.below(0x400) as u16;
                self.iwt(n, addr);
                if self.rng.below(4) == 0 {
                    // RAMB.
                    let b = self.rng.byte() & 1;
                    self.emit(&[0xA0, b, 0x3E, 0xDF]);
                }
                self.prefix_alt1();
                match self.rng.below(6) {
                    0 => self.emit(&[0x30 | n.min(11)]),
                    1 => self.emit(&[0x40 | n.min(11)]),
                    2 => self.emit(&[0x90]),
                    3 => {
                        let (m, k) = (self.free(), self.rng.byte());
                        let alt = self.rng.pick(&[0x3D, 0x3E]);
                        self.emit(&[alt, 0xA0 | m, k]);
                    }
                    4 => {
                        let (m, k) = (self.free(), self.rng.next() as u16 & 0x3FF);
                        let alt = self.rng.pick(&[0x3D, 0x3E]);
                        let [lo, hi] = k.to_le_bytes();
                        self.emit(&[alt, 0xF0 | m, lo, hi]);
                    }
                    _ => self.emit(&[0x4C]),
                }
            }
            9 => {
                // Plotting: a colour, the mode, pixels in a row, one read back.
                let (x, y) = (self.rng.byte(), self.rng.byte() & 0x3F);
                self.emit(&[0xA1, x, 0xA2, y]);
                if self.rng.below(3) == 0 {
                    let m = self.rng.byte() & 0x1F;
                    self.emit(&[0xA0, m, 0x3D, 0x4E]);
                }
                let c = self.rng.byte();
                self.emit(&[0xA0, c, 0x4E]);
                for _ in 0..self.rng.below(10) {
                    self.emit(&[0x4C]);
                }
                if self.rng.below(2) == 0 {
                    self.emit(&[0x3D, 0x4C]);
                }
            }
            10 => {
                // The ROM buffer: R14 set, ROMB, the reads.
                let v = self.rng.next() as u16;
                if self.rng.below(3) == 0 {
                    let b = self.rng.byte() & 3;
                    self.emit(&[0xA0, b, 0x3F, 0xDF]);
                }
                self.iwt(14, v);
                for _ in 0..self.rng.below(3) + 1 {
                    self.prefix();
                    let op = self.rng.pick(&[0xEF, 0xDF, 0xDE, 0xEE]);
                    self.emit(&[op]);
                }
            }
            11 => {
                // A jump forward: IWT R15, JMP, or MOVE R15.
                let skip = self.rng.below(4) as u16;
                let base = self.base;
                let target = |len: usize| base + len as u16 + 1 + skip;
                match self.rng.below(3) {
                    0 => {
                        let t = target(self.code.len() + 3);
                        self.iwt(15, t);
                    }
                    1 => {
                        let t = target(self.code.len() + 4);
                        self.iwt(8, t);
                        self.emit(&[0x98]);
                    }
                    _ => {
                        let t = target(self.code.len() + 5);
                        self.iwt(9, t);
                        self.emit(&[0x29, 0x1F]);
                    }
                }
                for _ in 0..=skip {
                    self.simple_byte();
                }
            }
            12 => {
                // LINK, and the multiplier's long forms.
                let op = 0x91 + self.rng.below(4) as u8;
                self.emit(&[op]);
                self.prefix_alt1();
                self.emit(&[0x9F]);
            }
            _ => {
                if self.rng.below(4) == 0 {
                    self.emit(&[0x02]);
                } else {
                    self.simple();
                }
            }
        }
    }

    fn prefix_alt1(&mut self) {
        if self.rng.below(2) == 0 {
            self.emit(&[0x3D]);
        }
    }

    /// A one-byte instruction, prefixes included, as after a jump.
    fn simple_byte(&mut self) {
        let len = self.code.len();
        self.simple();
        // Only the last byte: a prefix stays in effect for what follows.
        let last = self.code[self.code.len() - 1];
        self.code.truncate(len);
        let op = if self.rng.below(4) == 0 { self.rng.pick(&[0x3D, 0x3E, 0x3F, 0x21, 0xB2, 0x13]) } else { last };
        self.emit(&[op]);
    }
}

/// How a chip is set up and started, by the S-CPU's writes.
struct Setup {
    version: u8,
    writes: Vec<(u16, u8)>,
    /// Where the code starts.
    start: u16,
}

fn setup(rng: &mut Rng, version: u8, start: u16, pbr: u8) -> Setup {
    let clsr = rng.byte() & 1;
    let cfgr = if rng.below(2) == 0 { 0x20 } else { 0 } | if rng.below(4) == 0 { 0x80 } else { 0 };
    let scmr = 0x18 | (rng.byte() & 0x25);
    let mut writes = vec![(0x3034, pbr), (0x3037, cfgr), (0x3038, rng.byte() & 0x1F), (0x3039, clsr), (0x303A, scmr)];
    for n in 0..15u16 {
        let v = rng.next() as u16;
        writes.push((0x3000 + 2 * n, v as u8));
        writes.push((0x3001 + 2 * n, (v >> 8) as u8));
    }
    writes.push((0x301E, start as u8));
    writes.push((0x301F, (start >> 8) as u8));
    Setup { version, writes, start }
}

fn chip(s: &Setup, rom: &[u8], ram: &mut [u8]) -> Gsu {
    let mut gsu = Gsu::new(s.version);
    for &(addr, value) in &s.writes {
        gsu.write(addr, value, rom, ram);
    }
    gsu
}

/// The lines of the chips' listings that differ.
fn differences(a: &Gsu, b: &Gsu) -> String {
    let (a, b) = (format!("{a:#?}"), format!("{b:#?}"));
    a.lines()
        .zip(b.lines())
        .filter(|(x, y)| x != y)
        .map(|(x, y)| format!("interpreter {x}\n   compiled {y}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// How the chips and their RAMs differ, if they do.
fn mismatch(a: &Gsu, b: &Gsu, ram_a: &[u8], ram_b: &[u8]) -> Option<String> {
    if a != b {
        return Some(differences(a, b));
    }
    if ram_a == ram_b {
        return None;
    }
    let i = (0..ram_a.len()).find(|&i| ram_a[i] != ram_b[i])?;
    Some(format!("RAM at ${i:05X}: interpreter {:02X}, compiled {:02X}", ram_a[i], ram_b[i]))
}

/// The first instruction after which the chips differ, run from `chip` and `ram` up to master
/// cycle `target` one at a time; else (a block that differs only when it runs on, or entered
/// between its instructions) the shortest run from there after which they differ, with the
/// interpreter's instructions in it.
fn first_difference(chip: &Gsu, ram: &[u8], rom: &[u8], target: u64, engine: &mut dyn GsuEngine) -> String {
    let (mut a, mut b, mut ram_a, mut ram_b) = (chip.clone(), chip.clone(), ram.to_vec(), ram.to_vec());
    while a.clock < target {
        let (pc, sfr) = (a.r[15].wrapping_sub(1), a.sfr);
        let at = usize::from(pc) & !0xF;
        let bytes: Vec<u8> = (0..32).map(|i| a.cache[(at + i) % 512]).collect();
        let t = a.clock + 1;
        a.run_until(t, rom, &mut ram_a);
        b.run_compiled(t, rom, &mut ram_b, engine);
        if let Some(d) = mismatch(&a, &b, &ram_a, &ram_b) {
            return format!(
                "after the instruction at ${pc:04X} (SFR {sfr:04X}, cached code from ${at:04X}: {bytes:02X?}):\n{d}"
            );
        }
    }
    // The shortest run from `chip` after which they differ.
    let mut t = chip.clock + 1;
    while t <= target {
        let (mut a, mut b, mut ram_a, mut ram_b) = (chip.clone(), chip.clone(), ram.to_vec(), ram.to_vec());
        a.run_until(t, rom, &mut ram_a);
        b.run_compiled(t, rom, &mut ram_b, engine);
        if let Some(d) = mismatch(&a, &b, &ram_a, &ram_b) {
            let mut trace = String::new();
            let (mut c, mut ram_c) = (chip.clone(), ram.to_vec());
            while c.clock < t {
                trace += &format!(
                    "  ${:04X} op {:02X} clock {} sfr {:04X}\n",
                    c.r[15].wrapping_sub(1),
                    c.pipe,
                    c.clock,
                    c.sfr
                );
                let n = c.clock + 1;
                c.run_until(n, rom, &mut ram_c);
            }
            return format!("none when run one instruction at a time; from {chip:?}\nup to {t}:\n{trace}{d}");
        }
        t += 1;
    }
    "none when run one instruction at a time".into()
}

/// Run the program of `rom` and `ram` set up by `s` on both chips for `slices` runs, the S-CPU
/// meddling between them. Half of the programs have their code compiled the first time it runs,
/// which has the most of it run compiled, half the second, as games do.
fn compare(name: &str, rng: &mut Rng, s: &Setup, rom: &[u8], ram: Vec<u8>, slices: usize) {
    let Some(mut engine) = oksfc_jit::gsu_engine(rng.below(2) == 0) else {
        eprintln!("skipping: no GSU compiler on this platform");
        return;
    };
    let (mut ram_a, mut ram_b, mut ram_before) = (ram.clone(), ram.clone(), ram);
    let mut a = chip(s, rom, &mut ram_a);
    let mut b = chip(s, rom, &mut ram_b);
    let mut target = a.clock;
    for slice in 0..slices {
        target += rng.below(400) + 1;
        let mut writes = Vec::new();
        match rng.below(40) {
            0 => writes.push((0x303A, a.scmr & !0x08)),
            1 => writes.push((0x303A, a.scmr & !0x10)),
            2 | 3 => writes.push((0x303A, a.scmr | 0x18)),
            4 => writes.push((0x3100 + rng.below(0x200) as u16, rng.byte())),
            5 => writes.push((0x3030, 0)),
            6 => writes.push((0x3039, a.clsr ^ 1)),
            7 => writes.push((0x3037, a.cfgr ^ 0x20)),
            8 => writes.push((0x303A, a.scmr ^ (rng.byte() & 0x25))),
            _ => {}
        }
        if !a.running() && rng.below(3) == 0 {
            // Started again, its cache kept.
            writes.push((0x301E, s.start as u8));
            writes.push((0x301F, (s.start >> 8) as u8));
        }
        for (addr, value) in writes {
            a.write(addr, value, rom, &mut ram_a);
            b.write(addr, value, rom, &mut ram_b);
        }
        let before = a.clone();
        ram_before.copy_from_slice(&ram_a);
        // Every fourth run, both chips record their writes to RAM, and go back to where they
        // started, to run again: going back undoes all that they wrote.
        let recorded = slice % 4 == 1;
        for pass in 0..1 + usize::from(recorded) {
            let recording = recorded && pass == 0;
            if recording {
                a.record();
                b.record();
            }
            a.run_until(target, rom, &mut ram_a);
            b.run_compiled(target, rom, &mut ram_b, engine.as_mut());
            if let Some(d) = mismatch(&a, &b, &ram_a, &ram_b) {
                let first = first_difference(&before, &ram_before, rom, target, engine.as_mut());
                panic!("{name}: the chips differ after run {slice}, up to master cycle {target}:\n{d}\nfirst {first}");
            }
            if recording {
                for (chip, ram, by) in [(&mut a, &mut ram_a, "interpreted"), (&mut b, &mut ram_b, "compiled")] {
                    chip.go_back(&before, ram);
                    if *chip != before || *ram != ram_before {
                        let differs = ram.iter().zip(&ram_before).position(|(x, y)| x != y);
                        panic!(
                            "{name}: run {slice}, {by}, gone back: the chip {}, the first byte of RAM that differs {differs:?}",
                            if *chip == before { "as before" } else { "differs" },
                        );
                    }
                }
            }
        }
    }
}

/// ROM and RAM of random bytes, mostly of sizes that are powers of two, which compiled code
/// reads and writes itself, else through the interpreter's functions.
fn memories(rng: &mut Rng) -> (Vec<u8>, Vec<u8>) {
    let (rom, ram) =
        rng.pick(&[(0x10000, 0x20000), (0x10000, 0x20000), (0x10000, 0x8000), (0x18000, 0x20000), (0x10000, 0x18000)]);
    ((0..rom).map(|_| rng.byte()).collect(), (0..ram).map(|_| rng.byte()).collect())
}

#[test]
fn random_bytes_run_alike_compiled() {
    let seeds: Vec<u64> = (1..=1000).collect();
    ok_test::each(&seeds, |&seed| {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let (rom, ram) = memories(&mut rng);
        let version = if seed % 3 == 0 { MC1 } else { GSU2 };
        let pbr = rng.pick(&[0x00, 0x00, 0x01, 0x70]);
        let start = rng.below(0x1F0) as u16;
        let s = setup(&mut rng, version, start, pbr);
        compare(&format!("random bytes, seed {seed}"), &mut rng, &s, &rom, ram, 400);
    });
}

/// A loop whose jump goes back to the instruction after one that wrote R14, as Doom's loops of
/// PLOTs do, runs compiled: the block that holds the loop takes the ROM buffer's read as due
/// at that instruction, where the jump links to its resume entry, and the jump back, which
/// leaves it undone, gives the instruction a block of its own, which the next run enters. The
/// interpreter runs only STOP.
#[test]
fn a_loop_back_to_after_a_write_of_r14_runs_compiled() {
    let Some(mut engine) = oksfc_jit::gsu_engine(true) else {
        eprintln!("skipping: no GSU compiler on this platform");
        return;
    };
    let (rom, mut ram) = (vec![0; 0x10000], vec![0; 0x20000]);
    // From the cache: NOP; IBT R12, #64; IBT R13, #$08; IWT R14, #$1234; at $0008 INC R0,
    // LOOP, NOP; STOP. Without the block of its own, each time round the loop ran INC R0.
    let code = [0x01, 0xAC, 0x40, 0xAD, 0x08, 0xFE, 0x34, 0x12, 0xD0, 0x3C, 0x01, 0x00, 0x01, 0x01, 0x01, 0x01];
    let mut gsu = Gsu::new(GSU2);
    for (i, &b) in code.iter().enumerate() {
        gsu.write(0x3100 + i as u16, b, &rom, &mut ram);
    }
    for (addr, value) in [(0x303A, 0x18), (0x301E, 0x00), (0x301F, 0x00)] {
        gsu.write(addr, value, &rom, &mut ram);
    }
    let mut interpreted = 0;
    while gsu.running() {
        if gsu.compiled_may_run(&rom) && engine.run(&mut gsu, u64::MAX, &rom, &mut ram) == Ran::Compiled {
            continue;
        }
        interpreted += 1;
        let next = gsu.clock + 1;
        gsu.run_until(next, &rom, &mut ram);
    }
    assert_eq!(gsu.r[0], 64);
    assert_eq!(interpreted, 1);
}

/// A run that stops before STOP stops before one that compiled code reaches where a block
/// linked to held another instruction as it was compiled: the block, whose start finds that
/// the cache holds STOP there now, leaves the run as it is after the block that linked to it.
#[test]
fn a_run_stops_before_a_stop_where_a_block_linked_to_was_compiled() {
    let Some(mut engine) = oksfc_jit::gsu_engine(true) else {
        eprintln!("skipping: no GSU compiler on this platform");
        return;
    };
    let (rom, mut ram) = (vec![0; 0x10000], vec![0; 0x20000]);
    // From the cache: INC R0; BRA $0010; NOP; at $0010 INC R1, STOP, and later STOP there.
    let mut lines = [0; 32];
    lines[..4].copy_from_slice(&[0xD0, 0x05, 0x0D, 0x01]);
    lines[16] = 0xD1;
    let mut gsu = Gsu::new(GSU2);
    let start = |gsu: &mut Gsu, lines: &[u8], ram: &mut Vec<u8>| {
        for (i, &b) in lines.iter().enumerate() {
            gsu.write(0x3100 + i as u16, b, &rom, ram);
        }
        for (addr, value) in [(0x303A, 0x18), (0x301E, 0x00), (0x301F, 0x00)] {
            gsu.write(addr, value, &rom, ram);
        }
    };
    // Once to compile both blocks and link the first to the second.
    start(&mut gsu, &lines, &mut ram);
    gsu.run_compiled(gsu.clock + 1000, &rom, &mut ram, engine.as_mut());
    assert!(!gsu.running());
    lines[16] = 0x00;
    start(&mut gsu, &lines, &mut ram);
    let (mut interpreted, mut ram_i) = (gsu.clone(), ram.clone());
    let target = gsu.clock + 1000;
    let at = interpreted.run_before_stop(target, &rom, &mut ram_i, None);
    assert_eq!(gsu.run_before_stop(target, &rom, &mut ram, Some(engine.as_mut())), at);
    assert!(at.is_some() && gsu.running());
    assert_eq!(gsu, interpreted);
}

/// A loop that runs from the cache and jumps out to code in ROM, which jumps back into the cache,
/// runs compiled: where the code of one side does not read the target of its jump itself, it
/// has the interpreter's read read it, and goes on in the block of the other. The interpreter
/// runs only STOP.
#[test]
fn a_loop_between_the_cache_and_rom_runs_compiled() {
    let Some(mut engine) = oksfc_jit::gsu_engine(true) else {
        eprintln!("skipping: no GSU compiler on this platform");
        return;
    };
    for version in [GSU2, MC1] {
        for clsr in [0, 1] {
            // In the cache: IBT R12, #64; IWT R13, #$0006; NOP; at $0006 INC R0, IWT R15, #$8000,
            // NOP; at $000B STOP. In ROM at $8000: INC R1, LOOP, NOP, IWT R15, #$000B, NOP.
            let code = [0xAC, 0x40, 0xFD, 0x06, 0x00, 0x01, 0xD0, 0xFF, 0x00, 0x80, 0x01, 0x00, 0x01, 0x01, 0x01, 0x01];
            let (mut rom, mut ram) = (vec![0; 0x10000], vec![0; 0x20000]);
            rom[..7].copy_from_slice(&[0xD1, 0x3C, 0x01, 0xFF, 0x0B, 0x00, 0x01]);
            let mut gsu = Gsu::new(version);
            for (i, &b) in code.iter().enumerate() {
                gsu.write(0x3100 + i as u16, b, &rom, &mut ram);
            }
            for (addr, value) in [(0x3039, clsr), (0x303A, 0x18), (0x301E, 0x00), (0x301F, 0x00)] {
                gsu.write(addr, value, &rom, &mut ram);
            }
            let mut interpreted = 0;
            while gsu.running() {
                if gsu.compiled_may_run(&rom) && engine.run(&mut gsu, u64::MAX, &rom, &mut ram) == Ran::Compiled {
                    continue;
                }
                interpreted += 1;
                let next = gsu.clock + 1;
                gsu.run_until(next, &rom, &mut ram);
            }
            assert_eq!((gsu.r[0], gsu.r[1]), (64, 64), "version {version}, CLSR {clsr}");
            assert_eq!(interpreted, 1, "version {version}, CLSR {clsr}");
        }
    }
}

/// Star Fox's form of loop on the MC1 runs compiled: it starts in the middle of the line of the
/// CACHE before it, which the cache never fills, so that its code there is read from ROM on
/// every iteration, while the cache fills its next line, which it then reads from there, the
/// first byte again from ROM. Compiled code has the interpreter's read read the bytes where it
/// goes from one to the other, and goes on in the block of where each came from. The GSU-2
/// runs it alike.
#[test]
fn a_loop_from_rom_into_the_cache_runs_compiled() {
    let Some(mut engine) = oksfc_jit::gsu_engine(true) else {
        eprintln!("skipping: no GSU compiler on this platform");
        return;
    };
    for version in [MC1, GSU2] {
        for clsr in [0, 1] {
            // In ROM at $8000: IBT R12, #64; IWT R13, #$8008; NOP; NOP; CACHE; at $8008 INC R0,
            // INC R1, six NOPs; at $8010 INC R2, LOOP, NOP; STOP.
            let code = [
                0xAC, 0x40, 0xFD, 0x08, 0x80, 0x01, 0x01, 0x02, 0xD0, 0xD1, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0xD2,
                0x3C, 0x01, 0x00,
            ];
            let (mut rom, mut ram) = (vec![0; 0x10000], vec![0; 0x20000]);
            rom[..code.len()].copy_from_slice(&code);
            let mut gsu = Gsu::new(version);
            for (addr, value) in [(0x3039, clsr), (0x303A, 0x18), (0x301E, 0x00), (0x301F, 0x80)] {
                gsu.write(addr, value, &rom, &mut ram);
            }
            let (mut interpreted, mut alone, mut ram_alone) = (0, gsu.clone(), ram.clone());
            while gsu.running() {
                if gsu.compiled_may_run(&rom) && engine.run(&mut gsu, u64::MAX, &rom, &mut ram) == Ran::Compiled {
                    continue;
                }
                interpreted += 1;
                let next = gsu.clock + 1;
                gsu.run_until(next, &rom, &mut ram);
            }
            while alone.running() {
                let next = alone.clock + 1;
                alone.run_until(next, &rom, &mut ram_alone);
            }
            assert_eq!(gsu, alone, "version {version}, CLSR {clsr}");
            assert_eq!(gsu.r[..3], [64, 64, 64], "version {version}, CLSR {clsr}");
            // On the MC1, STOP.
            if version == MC1 {
                assert_eq!(interpreted, 1, "CLSR {clsr}");
            }
        }
    }
}

/// A loop in ROM out of the cache's window that runs up to a CACHE, which moves the window to
/// the CACHE's line: its code from the first pass reads that line, which lies in the window on
/// the passes after, and its key gets a block that ends before the window.
#[test]
fn a_loop_up_to_a_cache_that_moves_the_window_runs_compiled() {
    let Some(mut engine) = oksfc_jit::gsu_engine(true) else {
        eprintln!("skipping: no GSU compiler on this platform");
        return;
    };
    for version in [MC1, GSU2] {
        for clsr in [0, 1] {
            // In ROM at $8000: IBT R12, #64; IWT R13, #$8006; NOP; at $8006 INC R0, INC R1,
            // eight NOPs; at $8010 CACHE, INC R2, LOOP, NOP; STOP.
            let code = [
                0xAC, 0x40, 0xFD, 0x06, 0x80, 0x01, 0xD0, 0xD1, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x02,
                0xD2, 0x3C, 0x01, 0x00,
            ];
            let (mut rom, mut ram) = (vec![0; 0x10000], vec![0; 0x20000]);
            rom[..code.len()].copy_from_slice(&code);
            let mut gsu = Gsu::new(version);
            for (addr, value) in [(0x3039, clsr), (0x303A, 0x18), (0x301E, 0x00), (0x301F, 0x80)] {
                gsu.write(addr, value, &rom, &mut ram);
            }
            let (mut interpreted, mut alone, mut ram_alone) = (0, gsu.clone(), ram.clone());
            while gsu.running() {
                if gsu.compiled_may_run(&rom) && engine.run(&mut gsu, u64::MAX, &rom, &mut ram) == Ran::Compiled {
                    continue;
                }
                interpreted += 1;
                let next = gsu.clock + 1;
                gsu.run_until(next, &rom, &mut ram);
            }
            while alone.running() {
                let next = alone.clock + 1;
                alone.run_until(next, &rom, &mut ram_alone);
            }
            assert_eq!(gsu, alone, "version {version}, CLSR {clsr}");
            assert_eq!(gsu.r[..3], [64, 64, 64], "version {version}, CLSR {clsr}");
            // Each pass would leave the instructions at $8006-$800F to the interpreter. Their
            // keys get their blocks on the second pass, which runs them there at once: of these
            // instructions, the interpreter runs only the first, once, on the GSU-2, where its
            // read after the first LOOP loads the rest of the line that the loop leaves.
            // Besides, the GSU-2 interprets the NOP after that LOOP and the INC after the first
            // CACHE, and both STOP.
            let expected = if version == MC1 { 1 } else { 4 };
            assert_eq!(interpreted, expected, "version {version}, CLSR {clsr}");
        }
    }
}

/// A loop in the cache whose branch, taken on the first pass and on no other, leaves the line
/// that the MC1 fills, to which the loop jumps back in its middle: the cache holds the line's
/// code up to the branch's instruction after it, and the code past it, which the passes after
/// run, is read from ROM.
#[test]
fn a_loop_past_what_the_cache_holds_of_a_line_runs_compiled() {
    let Some(mut engine) = oksfc_jit::gsu_engine(true) else {
        eprintln!("skipping: no GSU compiler on this platform");
        return;
    };
    for version in [MC1, GSU2] {
        for clsr in [0, 1] {
            // In ROM at $8000: CACHE; IBT R12, #64; IWT R13, #$8014; NOPs; at $8014 INC R0,
            // BCC $8020, INC R1, LOOP, NOP, STOP; NOPs; at $8020 WITH R3, SUB R3 (which sets
            // CY), LOOP, NOP, STOP.
            let mut code = vec![0x02, 0xAC, 0x40, 0xFD, 0x14, 0x80];
            code.resize(0x14, 0x01);
            code.extend([0xD0, 0x0C, 0x09, 0xD1, 0x3C, 0x01, 0x00]);
            code.resize(0x20, 0x01);
            code.extend([0x23, 0x63, 0x3C, 0x01, 0x00]);
            let (mut rom, mut ram) = (vec![0; 0x10000], vec![0; 0x20000]);
            rom[..code.len()].copy_from_slice(&code);
            let mut gsu = Gsu::new(version);
            for (addr, value) in [(0x3039, clsr), (0x303A, 0x18), (0x301E, 0x00), (0x301F, 0x80)] {
                gsu.write(addr, value, &rom, &mut ram);
            }
            let (mut interpreted, mut alone, mut ram_alone) = (0, gsu.clone(), ram.clone());
            while gsu.running() {
                if gsu.compiled_may_run(&rom) && engine.run(&mut gsu, u64::MAX, &rom, &mut ram) == Ran::Compiled {
                    continue;
                }
                interpreted += 1;
                let next = gsu.clock + 1;
                gsu.run_until(next, &rom, &mut ram);
            }
            while alone.running() {
                let next = alone.clock + 1;
                alone.run_until(next, &rom, &mut ram_alone);
            }
            assert_eq!(gsu, alone, "version {version}, CLSR {clsr}");
            assert_eq!(gsu.r[..2], [64, 64], "version {version}, CLSR {clsr}");
            // The MC1 would interpret the INC R1 on every pass after the first, as the cache
            // holds it but not the LOOP after it; it interprets STOP. The GSU-2, which loads the
            // rest of a line that a jump leaves, interprets the instruction after the CACHE,
            // the instructions after the branch and after the first LOOP and their targets,
            // which their reads loaded, and STOP.
            let expected = if version == MC1 { 1 } else { 6 };
            assert_eq!(interpreted, expected, "version {version}, CLSR {clsr}");
        }
    }
}

/// Doom's form of loop: a loop in a line that the cache holds, after which the code runs on
/// into the next line, which it has not loaded. The code after the loop runs compiled up to the
/// line's last instruction, which has the interpreter's read read the next line's first byte,
/// and goes on in the block of code in ROM in the window. The interpreter runs only STOP;
/// each instruction from the loop up to the line's end was its once, as every block holding
/// one found the next line not loaded.
#[test]
fn code_after_a_loop_that_runs_into_a_line_not_loaded_runs_compiled() {
    let Some(mut engine) = oksfc_jit::gsu_engine(true) else {
        eprintln!("skipping: no GSU compiler on this platform");
        return;
    };
    for version in [GSU2, MC1] {
        for clsr in [0, 1] {
            // In the cache: IBT R5, #64; at $0002 INC R1, DEC R5, BNE $0002, NOP; nine INC R2
            // up to $000F. In ROM at $0010, which the cache has not loaded: INC R3, STOP.
            let code = [0xA5, 0x40, 0xD1, 0xE5, 0x08, 0xFC, 0x01, 0xD2, 0xD2, 0xD2, 0xD2, 0xD2, 0xD2, 0xD2, 0xD2, 0xD2];
            let (mut rom, mut ram) = (vec![0; 0x10000], vec![0; 0x20000]);
            rom[0x10..0x13].copy_from_slice(&[0xD3, 0x00, 0x01]);
            let mut gsu = Gsu::new(version);
            for (i, &b) in code.iter().enumerate() {
                gsu.write(0x3100 + i as u16, b, &rom, &mut ram);
            }
            for (addr, value) in [(0x3039, clsr), (0x303A, 0x18), (0x301E, 0x00), (0x301F, 0x00)] {
                gsu.write(addr, value, &rom, &mut ram);
            }
            let (mut interpreted, mut alone, mut ram_alone) = (0, gsu.clone(), ram.clone());
            while gsu.running() {
                if gsu.compiled_may_run(&rom) && engine.run(&mut gsu, u64::MAX, &rom, &mut ram) == Ran::Compiled {
                    continue;
                }
                interpreted += 1;
                let next = gsu.clock + 1;
                gsu.run_until(next, &rom, &mut ram);
            }
            while alone.running() {
                let next = alone.clock + 1;
                alone.run_until(next, &rom, &mut ram_alone);
            }
            assert_eq!(gsu, alone, "version {version}, CLSR {clsr}");
            assert_eq!(gsu.r[1..4], [64, 9, 1], "version {version}, CLSR {clsr}");
            assert_eq!(interpreted, 1, "version {version}, CLSR {clsr}");
        }
    }
}

/// A block of the cache compiled with the window from $0010, which runs into $0200, entered
/// once a CACHE has moved the window to $0000, where it holds the block's first line but not
/// its last: the block leaves before anything, and its key gets a block that ends at the
/// window's edge, which the next pass that enters there runs. The line at $0000, which the
/// window now holds where the block's last line was, is loaded and holds the same bytes, so
/// that only the window's check keeps the block from running them from the cache.
#[test]
fn a_block_of_the_cache_that_the_window_no_longer_holds_the_end_of_is_compiled_again() {
    let Some(mut engine) = oksfc_jit::gsu_engine(true) else {
        eprintln!("skipping: no GSU compiler on this platform");
        return;
    };
    for version in [GSU2, MC1] {
        for clsr in [0, 1] {
            // In ROM: at $0000 INC R2, JMP R11, NOP; at $0003 and $0010 CACHE, IWT R15, #$01F8,
            // NOP. At $0020 jumps that each set R11 to the next: to $0010 and to $01F8, with the
            // window from $0010; to $0003, which moves it to $0000; to $0000, which loads that
            // line; to $01F8, whose block starts at $01F9 after the interpreter's step of the
            // jump's target, and to $01F9; STOP. At $01F8 eight INC R1; at $0200 as at $0000.
            let mut code = vec![0xD2, 0x9B, 0x01, 0x02, 0xFF, 0xF8, 0x01, 0x01];
            code.resize(0x10, 0x01);
            code.extend([0x02, 0xFF, 0xF8, 0x01, 0x01]);
            code.resize(0x20, 0x01);
            let passes = [0x0010, 0x01F8, 0x0003, 0x0000, 0x01F8, 0x01F9];
            for (k, &target) in passes.iter().enumerate() {
                let next = 0x20 + 7 * (k as u16 + 1);
                let [lo, hi] = next.to_le_bytes();
                let [t_lo, t_hi] = u16::to_le_bytes(target);
                code.extend([0xFB, lo, hi, 0xFF, t_lo, t_hi, 0x01]);
            }
            code.extend([0x00, 0x01]);
            let (mut rom, mut ram) = (vec![0; 0x10000], vec![0; 0x20000]);
            rom[..code.len()].copy_from_slice(&code);
            rom[0x1F8..0x200].fill(0xD1);
            rom[0x200..0x203].copy_from_slice(&code[..3]);
            let mut gsu = Gsu::new(version);
            for (addr, value) in
                [(0x3039, clsr), (0x303A, 0x18), (0x3016, 0x20), (0x3017, 0x00), (0x301E, 0x00), (0x301F, 0x00)]
            {
                gsu.write(addr, value, &rom, &mut ram);
            }
            // The instructions that the interpreter runs in the last pass.
            let (mut last, mut alone, mut ram_alone) = (Vec::new(), gsu.clone(), ram.clone());
            while gsu.running() {
                if gsu.compiled_may_run(&rom) && engine.run(&mut gsu, u64::MAX, &rom, &mut ram) == Ran::Compiled {
                    continue;
                }
                if gsu.r[11] == 0x20 + 7 * passes.len() as u16 {
                    last.push(gsu.r[15].wrapping_sub(1));
                }
                let next = gsu.clock + 1;
                gsu.run_until(next, &rom, &mut ram);
            }
            while alone.running() {
                let next = alone.clock + 1;
                alone.run_until(next, &rom, &mut ram_alone);
            }
            assert_eq!(gsu, alone, "version {version}, CLSR {clsr}");
            assert_eq!(gsu.r[1..3], [39, 7], "version {version}, CLSR {clsr}");
            // On the GSU-2, the instruction at the window's edge, whose next byte the block
            // may not read, and STOP; the MC1, which does not fill the line that a jump enters
            // in its middle, runs that code from ROM, and interprets STOP.
            let expected: &[u16] = if version == GSU2 { &[0x01FF, 0x004A] } else { &[0x004A] };
            assert_eq!(last, expected, "version {version}, CLSR {clsr}");
        }
    }
}

#[test]
fn programs_run_alike_compiled() {
    let seeds: Vec<u64> = (1..=1000).collect();
    ok_test::each(&seeds, |&seed| {
        let mut rng = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
        // In the cache from its start, or in ROM out of the cache's window (at $0000-$01FF
        // until a CACHE moves it) from a byte that may be in the middle of a line.
        let outside = seed % 4 == 3;
        let base = if outside { 0x8000 | rng.below(16) as u16 } else { 0 };
        let mut g = Gen { rng: &mut rng, base, code: if outside { vec![] } else { vec![0x02] } };
        while g.code.len() < 380 {
            g.chunk();
        }
        g.emit(&[0x00, 0x01]);
        let code = g.code;
        let (mut rom, mut ram) = memories(&mut rng);
        let version = if seed % 3 == 0 { MC1 } else { GSU2 };
        // In ROM (banks $00-$3F mirror $8000-$FFFF below), or in RAM.
        let at = usize::from(base & 0x7FFF);
        let pbr = if seed % 4 == 1 {
            ram[..code.len()].copy_from_slice(&code);
            0x70
        } else {
            rom[at..at + code.len()].copy_from_slice(&code);
            0x00
        };
        let s = setup(&mut rng, version, base, pbr);
        compare(&format!("program, seed {seed}"), &mut rng, &s, &rom, ram, 600);
    });
}
