//! The Cx4's compiled program against its interpreter: programs run on two chips, one with each,
//! which must be alike (registers, flags, stack, RAM, cache pages, clock, the access to the
//! cartridge's bus under way) after every run up to a cycle at which the S-CPU might have the
//! chip catch up, and so must their runs ahead while the S-CPU polls the busy flag and their
//! runs to where the program stops. The programs are random words, biased toward the jumps and
//! calls within the page, the reads of ROM and the waits for them, with the registers, RAM, the
//! base address, the wait states and the locks of the cache pages random too. Forms that games
//! run in loops have tests of their own, which find them compiled.

use oksfc_core::cx4::{Activity, Cx4, Cx4Engine, MASK, Regs};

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
}

/// The S-CPU writes `v` to `addr` of bank $00, the chip caught up.
fn poke(chip: &mut Cx4, rom: &[u8], addr: u16, v: u8) {
    let now = chip.r.cycles;
    chip.write(u32::from(addr), v, now, rom);
}

/// What differs between states `a` (compiled) and `b` (interpreted): the fields, each with the
/// first byte or word of an array that differs.
fn differences(a: &Regs, b: &Regs) -> String {
    let mut out = Vec::new();
    macro_rules! field {
        ($($f:ident),*) => {$(
            if a.$f != b.$f {
                out.push(format!("{}: {:X?} vs {:X?}", stringify!($f), a.$f, b.$f));
            }
        )*};
    }
    field!(cycles, activity, fill_until, suspend_until, cache_page, pc, a, flags, mach, macl, mbr, mar, romb, ramb);
    field!(dpr, p, gpr, stack, sp, skip, bus, tags, irq_flag, irq_line);
    for (name, x, y) in [("RAM", &a.ram[..], &b.ram[..])] {
        if let Some(i) = (0..x.len()).find(|&i| x[i] != y[i]) {
            out.push(format!("{name} at ${i:03X}: ${:02X} vs ${:02X}", x[i], y[i]));
        }
    }
    if let Some(i) = (0..a.cache.len()).find(|&i| a.cache[i] != b.cache[i]) {
        out.push(format!("cache at {i}: ${:04X} vs ${:04X}", a.cache[i], b.cache[i]));
    }
    out.join("; ")
}

/// Panic with what differs if the states differ.
#[track_caller]
fn assert_alike(a: &Regs, b: &Regs, at: &str) {
    assert!(a == b, "{at}: compiled vs interpreted differ in {}", differences(a, b));
}

/// The engine, or `None` where there is no compiler.
fn engine() -> Option<Box<dyn Cx4Engine>> {
    let engine = oksfc_jit::cx4_engine();
    if engine.is_none() {
        eprintln!("skipping: no Cx4 compiler on this platform");
    }
    engine
}

/// A ROM of 64 KiB of random words, biased toward the forms of the programs.
fn random_rom(rng: &mut Rng) -> Vec<u8> {
    let mut rom = vec![0u8; 0x1_0000];
    for b in rom.chunks_mut(8) {
        b.copy_from_slice(&rng.next().to_le_bytes());
    }
    // The registers that have a name, and an operand of R0-R15 or a constant.
    let named = [0x00, 0x01, 0x02, 0x03, 0x08, 0x0C, 0x13, 0x1C, 0x20, 0x28, 0x2E, 0x2F, 0x50, 0x60];
    let mut i = 0;
    while i < rom.len() {
        let w = &mut rom[i..i + 2];
        i += 2;
        if w[1] & 4 == 0 && rng.below(2) == 0 {
            let n = named[rng.below(named.len() as u64) as usize];
            w[0] = (w[0] & 0x80) | n | if n >= 0x50 { rng.below(16) as u8 } else { 0 };
        }
        // Few stops, and far jumps and calls, so that the programs run long.
        if w[1] >= 0xFC && rng.below(8) != 0 {
            w[1] = rng.below(0xFC) as u8;
        }
        if matches!(w[1] >> 2, 0x02..=0x06 | 0x0A..=0x0E) && rng.below(4) != 0 {
            w[1] &= !2;
        }
        // More accesses to the cartridge's bus, through $2E and $2F, and waits for them: a
        // read of ROM, the next address and a wait, as the games have them, now and then.
        let op = match rng.below(24) {
            0 => Some(0x612E | rng.below(2) as u16),
            1 => Some(0xE12F),
            2 => Some(0x1C00),
            3 => Some(0x3C00),
            _ => None,
        };
        if let Some(op) = op {
            w.copy_from_slice(&op.to_le_bytes());
        }
        if rng.below(48) == 0 && i + 4 <= rom.len() {
            for op in [0x4000u16, 0x1C00] {
                rom[i..i + 2].copy_from_slice(&op.to_le_bytes());
                i += 2;
            }
        }
    }
    rom
}

#[test]
fn random_programs_run_as_the_interpreter_runs_them() {
    let Some(mut engine) = engine() else { return };
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for trial in 0..400 {
        let rom = random_rom(&mut rng);
        let mut chip = Cx4::new();
        chip.r.gpr = std::array::from_fn(|_| rng.next() as u32 & MASK);
        (chip.r.a, chip.r.ramb, chip.r.mar) =
            (rng.next() as u32 & MASK, rng.next() as u32 & MASK, rng.next() as u32 & MASK);
        (chip.r.dpr, chip.r.mbr) = (rng.next() as u16 & 0xFFF, rng.next() as u8);
        let f = rng.next();
        (chip.r.flags.z, chip.r.flags.c, chip.r.flags.n, chip.r.flags.v) =
            (f & 1 != 0, f & 2 != 0, f & 4 != 0, f & 8 != 0);
        chip.r.stack = std::array::from_fn(|_| rng.next() as u32 & 0x01_FFFF);
        chip.r.sp = rng.below(8) as u8;
        for b in chip.r.ram.iter_mut() {
            *b = rng.next() as u8;
        }
        // P and the instruction at which the program starts.
        let start = |rng: &mut Rng| {
            let (p, pc) = (rng.next() as u16, rng.next() as u8);
            [(0x7F4D, p as u8), (0x7F4E, (p >> 8) as u8 & 1), (0x7F4F, pc)]
        };
        let first = start(&mut rng);
        for (addr, v) in [
            (0x7F49, rng.next() as u8),
            (0x7F4A, rng.next() as u8 | 0x80),
            (0x7F4B, rng.below(2) as u8),
            (0x7F50, rng.next() as u8 & 0x77),
            (0x7F4C, rng.below(4) as u8),
        ]
        .into_iter()
        .chain(first)
        {
            poke(&mut chip, &rom, addr, v);
        }
        let mut slow = chip.clone();
        let mut t = chip.r.cycles;
        for run in 0..300 {
            let most = if rng.below(4) == 0 { 2000 } else { 8 };
            t += 1 + rng.below(most);
            let at = format!("trial {trial}, run {run}, to cycle {t}");
            assert_eq!(chip.stop_before(t, &rom, Some(engine.as_mut())), slow.stop_before(t, &rom, None), "{at}");
            let (mut ahead, mut slow_ahead) = (chip.clone(), slow.clone());
            let busy = ahead.run_busy(t, &rom, Some(engine.as_mut()));
            assert_eq!(busy, slow_ahead.run_busy(t, &rom, None), "{at}: running ahead");
            assert_alike(&ahead.r, &slow_ahead.r, &format!("{at}: running ahead"));
            chip.run_compiled(t, &rom, engine.as_mut());
            slow.run_until(t, &rom);
            assert_alike(&chip.r, &slow.r, &at);
            // Started again where it stops, and now and then elsewhere: out of the loops that
            // the jumps make, through more of the program.
            if chip.r.activity == Activity::Idle || rng.below(16) == 0 {
                for (addr, v) in start(&mut rng) {
                    poke(&mut chip, &rom, addr, v);
                    poke(&mut slow, &rom, addr, v);
                }
            } else if rng.below(32) == 0 {
                // Suspended for a while.
                let addr = 0x7F56 + rng.below(7) as u16;
                poke(&mut chip, &rom, addr, 0);
                poke(&mut slow, &rom, addr, 0);
            } else if rng.below(32) == 0 {
                // Other wait states.
                let v = rng.next() as u8 & 0x77;
                poke(&mut chip, &rom, 0x7F50, v);
                poke(&mut slow, &rom, 0x7F50, v);
            }
        }
    }
}

/// A ROM with `words` at program page 0, from $00:8000, the chip's base address there with
/// wait states `wait`, MAR 0, and the program started at instruction 0.
fn board(words: &[u16], wait: u8) -> (Cx4, Vec<u8>) {
    let mut rom: Vec<u8> = (0..0x1_0000u32).map(|i| (i * 7 + 3) as u8).collect();
    for (i, w) in words.iter().enumerate() {
        rom[2 * i..2 * i + 2].copy_from_slice(&w.to_le_bytes());
    }
    let mut chip = Cx4::new();
    chip.r.mar = 0;
    for (addr, v) in
        [(0x7F49, 0x00), (0x7F4A, 0x80), (0x7F4B, 0x00), (0x7F50, wait), (0x7F4D, 0), (0x7F4E, 0), (0x7F4F, 0)]
    {
        poke(&mut chip, &rom, addr, v);
    }
    (chip, rom)
}

/// Run the program until it stops, the engine where it can: the chip, and the instructions
/// that the interpreter ran.
fn run_to_stop(engine: &mut dyn Cx4Engine, mut chip: Cx4, rom: &[u8]) -> (Cx4, u32) {
    let mut interpreted = 0;
    while chip.r.activity == Activity::Running {
        let to = engine.run(&mut chip, u64::MAX, rom);
        while chip.r.cycles < to && chip.r.activity == Activity::Running {
            let next = chip.r.cycles + 1;
            chip.run_until(next, rom);
            interpreted += 1;
        }
        assert!(interpreted < 1000, "the interpreter runs the program");
    }
    (chip, interpreted)
}

/// The interpreter's run of the program to its stop.
fn interpreted(mut chip: Cx4, rom: &[u8]) -> Cx4 {
    while chip.r.activity == Activity::Running {
        let next = chip.r.cycles + 1;
        chip.run_until(next, rom);
    }
    chip
}

/// A loop over bytes of ROM, as the games read their tables, and a call that returns: compiled,
/// the interpreter running only the stop. The wait comes before the read ends, or after.
#[test]
fn a_loop_reading_rom_and_a_call_run_compiled() {
    let Some(mut engine) = engine() else { return };
    let words = [
        0x6440, // 00: mov A, #$40
        0xE060, // 01: st A, R0
        0x612E, // 02: read ROM at MAR
        0x4000, // 03: inc MAR
        0x1C00, // 04: wait
        0x6003, // 05: mov A, MBR
        0x8061, // 06: add A, R1
        0xE061, // 07: st A, R1
        0x6060, // 08: mov A, R0
        0x9401, // 09: sub A, #1
        0xE060, // 0A: st A, R0
        0x2601, // 0B: skip if Z
        0x0802, // 0C: jmp $02
        0x2810, // 0D: call $10
        0xFC00, // 0E: stop
        0xFC00, // 0F
        0x6061, // 10: mov A, R1
        0xACFF, // 11: xor A, #$FF
        0xE062, // 12: st A, R2
        0x3C00, // 13: ret
    ];
    for wait in [0x00, 0x10, 0x40, 0x70] {
        let (chip, rom) = board(&words, wait);
        let (compiled, interpreted_count) = run_to_stop(engine.as_mut(), chip.clone(), &rom);
        let reference = interpreted(chip, &rom);
        assert_alike(&compiled.r, &reference.r, &format!("wait states ${wait:02X}"));
        assert_eq!(interpreted_count, 1, "wait states ${wait:02X}: the interpreter runs the stop");
        let sum = (0..0x40u32).map(|i| u32::from(rom[i as usize])).sum::<u32>();
        assert_eq!(reference.r.gpr[1], sum & MASK, "the loop added the bytes of ROM");
    }
}

/// A loop of a multiplication and accesses to RAM, which only a far call leaves: the far call is
/// the interpreter's, which loads the other cache page, and the program goes on compiled there.
#[test]
fn a_far_call_goes_on_compiled_in_the_page_it_loads() {
    let Some(mut engine) = engine() else { return };
    let mut words = vec![0xFC00; 512];
    words[..12].copy_from_slice(&[
        0x6410, // 00: mov A, #$10
        0xE060, // 01: st A, R0
        0x6C00, // 02: ld RAMB byte 0 from RAM at DPR + 0
        0x600C, // 03: mov A, RAMB
        0x9C07, // 04: mul A, #7
        0x6002, // 05: mov A, MACL
        0xE00C, // 06: st A, RAMB
        0xEC00, // 07: st RAM at DPR + 0 from RAMB byte 0
        0x6060, // 08: mov A, R0
        0x9401, // 09: sub A, #1
        0xE060, // 0A: st A, R0
        0x0C0D, // 0B: jmp $0D if Z
    ]);
    words[12] = 0x0802; // 0C: jmp $02
    words[13] = 0x6701; // 0D: mov P, #1
    words[14] = 0x2A00; // 0E: far call $00 of page 1
    // 0F: stop. Page 1: mov A, #$55; st A, R5; ret.
    words[256..259].copy_from_slice(&[0x6455, 0xE065, 0x3C00]);
    let (mut chip, rom) = board(&words, 0x00);
    chip.r.ram[0] = 1;
    let (compiled, interpreted_count) = run_to_stop(engine.as_mut(), chip.clone(), &rom);
    let reference = interpreted(chip, &rom);
    assert_alike(&compiled.r, &reference.r, "the far call");
    // The far call, the return to page 0 and the stop.
    assert_eq!(interpreted_count, 3);
    assert_eq!(reference.r.ram[0], (7u64.pow(16) & 0xFF) as u8);
    assert_eq!(reference.r.gpr[5], 0x55);
}
