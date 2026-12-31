//! The JIT against the interpreter: random programs run on two consoles, one on each engine, which
//! must be alike after every frame (their whole save states). The programs work in RAM mostly, but
//! reach the scratchpad, registers and nothing too, at addresses that are no multiples of the size
//! as well, read registers that a load has not reached yet, and change their own code.

use std::ops::RangeInclusive;

use okps_core::arena::RAM_SIZE;
use okps_core::asm::{Asm, reg::*};
use okps_core::bus::STALE;
use okps_core::cpu::{dcic, sr};
use okps_core::system::{PlayStation, Setup};
use okps_jit::{Jit, JitConfig, lockstep};

/// As games run it; with none compiled, all of it run as new code is; with the most code run compiled; and with
/// blocks that do not jump to each other either, which comparing the consoles after each needs ([`lockstep`]).
const LAZY: JitConfig = JitConfig { linking: true, eager: false, compiles: true, cache: 32 << 20 };
const DECODED: JitConfig = JitConfig { compiles: false, ..LAZY };
const LINKED: JitConfig = JitConfig { linking: true, eager: true, ..LAZY };
const UNLINKED: JitConfig = JitConfig { linking: false, eager: true, ..LAZY };

/// Where the handler of exceptions has its variables: how far it is in the table of addresses to go on
/// at after a timer's interrupt, and that table.
const COUNTER: u32 = 0x200;
const TABLE: u32 = 0x400;
const ENTRIES: u32 = 256;
/// The programs, and how many instructions they have.
const CODE: u32 = 0x1_0000;
const INSNS: u32 = 0x1800;
const DATA: u32 = 0x4_0000;

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        ((u64::from(self.next()) * u64::from(n)) >> 32) as u32
    }

    fn one_in(&mut self, n: u32) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u32) as usize]
    }

    /// A register that programs compute with: few, so that they often need what was just computed.
    fn register(&mut self) -> u32 {
        self.pick(&[0, 2, 3, 4, 5, 6, 8, 9, 10, 31])
    }

    fn value(&mut self) -> u32 {
        match self.below(4) {
            0 => self.pick(&[0, 1, 0x7F, 0x80, 0xFFFF, 0x8000, 0x7FFF_FFFF, 0x8000_0000, 0xFFFF_FFFF, 0x0010_0000]),
            1 => self.below(64),
            _ => self.next(),
        }
    }
}

/// The registers that have addresses all the time: RAM in each segment, the scratchpad, the code,
/// the registers of devices, and nothing.
const BASES: [(u32, u32); 8] = [
    (16, 0x8000_0000 + DATA),
    (17, DATA),
    (18, 0xA000_0000 + DATA),
    (19, 0x1F80_0100),
    (20, 0x9F80_0200),
    (21, 0x8000_0000 + CODE + 0x3000),
    (22, 0x1F80_1100),
    (23, 0x8060_0000 + DATA),
];

/// The address of an access: a register and a displacement.
fn place(rng: &mut Rng, store: bool) -> (u32, u32) {
    let any = |rng: &mut Rng, of: u32| rng.below(2 * of).wrapping_sub(of) & 0xFFFF;
    let aligned = |rng: &mut Rng, of: u32| any(rng, of) & if rng.one_in(12) { 0xFFFF } else { 0xFFFC };
    match rng.below(40) {
        0..20 => {
            let base = rng.pick(&[16, 17, 18]);
            (base, aligned(rng, 0x100))
        }
        20..28 => {
            let base = rng.pick(&[19, 20]);
            (base, aligned(rng, 0x100))
        }
        // Past its end is nothing.
        28 => (20, 0x200 + aligned(rng, 8)),
        29 => (21, aligned(rng, 0x3000)),
        30 => (23, aligned(rng, 0x100)),
        // Timers 0 and 1, whose registers change nothing else, and any register to read.
        31..34 if store => (22, rng.below(0x20) & 0x1C),
        31..34 => {
            let at = rng.below(0x240).wrapping_sub(0x100) & 0xFFFC;
            (22, at)
        }
        34 if store => (22, 0xC00 + (rng.below(0x100) & 0xFE)),
        34 => (0, rng.next() & 0xFFFF),
        35 => (rng.register(), rng.next() & 0xFFFF),
        // The end of the address space, from where a displacement leads to its start.
        36 => (0, rng.pick(&[0xFFFC, 0xFFF0, 0x0040, 0x0044])),
        _ => (17, aligned(rng, 0x4000)),
    }
}

/// An instruction that is neither a jump nor a branch.
fn plain(rng: &mut Rng) -> u32 {
    let (s, t, d) = (rng.register(), rng.register(), rng.register());
    let three = |op: u32| op | s << 21 | t << 16 | d << 11;
    let immediate = |op: u32, v: u32| op << 26 | s << 21 | t << 16 | v & 0xFFFF;
    match rng.below(100) {
        0..18 => three(rng.pick(&[0x20, 0x21, 0x21, 0x21, 0x22, 0x23, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2A, 0x2B])),
        18..32 => {
            let op = rng.pick(&[8, 9, 9, 9, 0xA, 0xB, 0xC, 0xD, 0xE]);
            let v = rng.value();
            immediate(op, v)
        }
        32..36 => 0xF << 26 | t << 16 | rng.value() & 0xFFFF,
        36..42 => rng.pick(&[0, 2, 3]) | t << 16 | d << 11 | rng.below(32) << 6,
        42..45 => three(rng.pick(&[4, 6, 7])),
        45..49 => rng.pick(&[0x18, 0x19, 0x1A, 0x1B]) | s << 21 | t << 16,
        49..53 => rng.pick(&[0x10, 0x12]) | d << 11,
        53 => rng.pick(&[0x11, 0x13]) | s << 21,
        54..72 => {
            let op = rng.pick(&[0x20, 0x21, 0x22, 0x23, 0x23, 0x23, 0x24, 0x25, 0x26]);
            let (base, disp) = place(rng, false);
            op << 26 | base << 21 | t << 16 | disp
        }
        72..88 => {
            let op = rng.pick(&[0x28, 0x29, 0x2A, 0x2B, 0x2B, 0x2B, 0x2E]);
            let (base, disp) = place(rng, true);
            op << 26 | base << 21 | t << 16 | disp
        }
        88..94 => {
            // The GTE's registers, and commands.
            let n = rng.below(32);
            match rng.below(6) {
                0 => 0x12 << 26 | rng.pick(&[0, 2]) << 21 | t << 16 | n << 11,
                1 => 0x12 << 26 | rng.pick(&[4, 6]) << 21 | t << 16 | n << 11,
                2 => {
                    let (base, disp) = place(rng, false);
                    0x32 << 26 | base << 21 | n << 16 | disp
                }
                3 => {
                    let (base, disp) = place(rng, true);
                    0x3A << 26 | base << 21 | n << 16 | disp
                }
                _ => {
                    let command = rng.pick(&[0x01, 0x06, 0x0C, 0x12, 0x13, 0x16, 0x20, 0x28, 0x2D, 0x30, 0x3D]);
                    0x25 << 25 | rng.next() & 0x1FF_FFC0 | command
                }
            }
        }
        // LUI and ORI that make an address, and what loads from there: the last two are in a repetition of RAM, and
        // after the last of them, where nothing is.
        94 => 0xF << 26 | t << 16 | rng.pick(&[0x8004, 0x0004, 0x1F80, 0xA004, 0x8064, 0x0080]),
        // The system coprocessor's registers, and interrupts held back or let through.
        95 => 0x10 << 26 | t << 16 | rng.pick(&[8, 12, 13, 14]) << 11,
        96 => 0x10 << 26 | 4 << 21 | rng.pick(&[24, 25]) << 16 | 12 << 11,
        97 if rng.one_in(8) => rng.pick(&[0x0C, 0x0D, 0x4200_0010, 0xFC00_0000]),
        _ => 0,
    }
}

/// The program, two instructions or more at a time.
fn program(rng: &mut Rng) -> Vec<u32> {
    let mut code = Vec::new();
    while code.len() < INSNS as usize {
        if !rng.one_in(6) {
            code.push(plain(rng));
            continue;
        }
        let (s, t) = (rng.register(), rng.register());
        let at = code.len() as u32;
        let near = if rng.one_in(4) { rng.below(12).wrapping_sub(12) } else { rng.below(16) } & 0xFFFF;
        let far = |rng: &mut Rng| (CODE >> 2) + rng.below(INSNS);
        match rng.below(12) {
            0..7 => code.push(rng.pick(&[4, 5, 5, 6, 7]) << 26 | s << 21 | t << 16 | near),
            7 => code.push(1 << 26 | s << 21 | rng.pick(&[0, 1, 0x10, 0x11]) << 16 | near),
            8 => code.push(rng.pick(&[2, 3]) << 26 | far(rng)),
            _ => {
                // LUI, ORI, JR or JALR.
                let to = 4 * far(rng);
                let r = rng.pick(&[2, 8, 31]);
                code.extend([0x3C00_8000 | r << 16 | to >> 16, 0xD << 26 | r << 21 | r << 16 | to & 0xFFFF]);
                code.push(rng.pick(&[8, 9 | 31 << 11, 9 | r << 11]) | r << 21);
            }
        }
        if at & 0x3F != 0 {
            code.push(plain(rng));
        }
    }
    code
}

fn console(seed: u64) -> PlayStation {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut console = PlayStation::new(Setup::default()).unwrap();
    let bus = &mut console.bus;
    for (i, w) in program(&mut rng).into_iter().enumerate() {
        bus.set_ram_word(CODE + 4 * i as u32, w);
    }
    for i in 0..0x1000 {
        bus.set_ram_word(DATA - 0x2000 + 4 * i, rng.value());
    }
    for i in 0..ENTRIES {
        bus.set_ram_word(TABLE + 4 * i, 0x8000_0000 + CODE + 4 * rng.below(INSNS));
    }
    // An interrupt goes on at the next address of the table, another exception after the instruction.
    let handler = [
        0x401A_6800, // mfc0 k0, cause
        0x0000_0000,
        0x335A_007C, // andi k0, k0, 0x7C
        0x1740_000B, // bne k0, zero, other
        0x3C1B_1F80, // lui k1, 0x1F80
        0xAF60_1070, // sw zero, 0x1070(k1)
        0x8C1A_0000 | COUNTER,
        0x0000_0000,
        0x275A_0004,           // addiu k0, k0, 4
        0x335A_03FC,           // andi k0, k0, 0x3FC
        0xAC1A_0000 | COUNTER, // sw
        0x8F5A_0000 | TABLE,   // lw k0, TABLE(k0)
        0x0000_0000,
        0x0340_0008, // jr k0
        0x4200_0010, // rfe
        0x401A_7000, // other: mfc0 k0, epc
        0x0000_0000,
        0x275A_0004, // addiu k0, k0, 4
        0x0340_0008, // jr k0
        0x4200_0010, // rfe
    ];
    for (i, w) in handler.into_iter().enumerate() {
        bus.set_ram_word(0x80 + 4 * i as u32, w);
    }
    // Timer 2 requests an interrupt every so many cycles, and is the one that is let through.
    use okps_core::cpu::exec::{Bus, Size};
    for (at, v) in [(0x1F80_1128, 0x700 + rng.below(0x1000)), (0x1F80_1124, 0x58), (0x1F80_1074, 0x41)] {
        bus.write(at, Size::Word, v).unwrap();
    }
    let cpu = &mut console.cpu;
    for r in &mut cpu.r[1..] {
        *r = rng.value();
    }
    let enabled = sr::CU0 | sr::CU0 << 2 | 1 << 10;
    (cpu.r[24], cpu.r[25]) = (enabled | sr::IEC, enabled);
    for (r, v) in BASES {
        cpu.r[r as usize] = v;
    }
    cpu.cop0.sr = enabled | sr::IEC;
    cpu.jump(0x8000_0000 + CODE);
    console
}

/// Runs the program of `console` for `frames` frames on both engines.
fn compare(console: impl Fn() -> PlayStation, config: JitConfig, frames: u32) -> Result<okps_jit::JitStats, String> {
    compare_changing(console, config, frames, |_, _| ())
}

/// [`compare`], with `change` made to the consoles before each frame.
fn compare_changing(
    console: impl Fn() -> PlayStation,
    config: JitConfig,
    frames: u32,
    change: impl Fn(u32, &mut PlayStation),
) -> Result<okps_jit::JitStats, String> {
    let (mut interpreted, mut compiled) = (console(), console());
    let mut jit = Jit::new(config).unwrap();
    for frame in 0..frames {
        for console in [&mut interpreted, &mut compiled] {
            change(frame, console);
        }
        interpreted.run_frame();
        jit.run_frame(&mut compiled);
        if interpreted.save_state() != compiled.save_state() || interpreted.bus.tty != compiled.bus.tty {
            return Err(format!("the consoles differ by frame {frame}: {}", explain(console)));
        }
        // Writes to what the cache has of RAM are noted, also where compiled code had it filled.
        let bus = &compiled.bus;
        for (line, tag) in bus.cache.tags.into_iter().enumerate() {
            let at = (tag & 0xFFFF_F000) as usize + 16 * line;
            if tag & 0xF != 0 && tag & STALE == 0 && at < RAM_SIZE && !bus.arena.is_code(at) {
                return Err(format!("a write to {at:X} would not be noted after frame {frame}"));
            }
        }
    }
    Ok(jit.stats())
}

/// The first block after which the consoles differ.
fn explain(console: impl Fn() -> PlayStation) -> String {
    let (mut interpreted, mut compiled) = (console(), console());
    let mut jit = Jit::new(UNLINKED).unwrap();
    for _ in 0..8 {
        if let Err(e) = lockstep::run_frame_compared(&mut interpreted, &mut compiled, &mut jit, false) {
            return e;
        }
    }
    lockstep::NOT_FOUND.to_owned()
}

/// How often [`changing`] calls its function before that changes: more often than new code runs before it is
/// compiled, though it is one of many that the frame compiles.
const CALLS: u32 = 1000;

/// A program that calls a function [`CALLS`] times, has it add something else and calls it again, 20 times over.
/// `linked`: by JAL, from which compiled code goes on in the function itself; else by JALR, for which it
/// looks the function up.
fn changing(linked: bool) -> PlayStation {
    let mut a = Asm::new(0x8001_0000);
    a.li(S0, 0).li(S1, 20).la(T0, "function").label("round").li(S2, CALLS).label("call");
    if linked { a.jal("function") } else { a.jalr(RA, T0) }.nop();
    a.addiu(S2, S2, -1).bne(S2, ZERO, "call").nop();
    // The function adds the number of the round from now on.
    a.li(T1, 0x2610_0000).or(T1, T1, S1).sw(T1, 0, T0);
    // The cache has the function as it was until something else takes its place there.
    a.jal("elsewhere").nop();
    a.addiu(S1, S1, -1).bne(S1, ZERO, "round").nop().label("end").b("end").nop();
    a.pad_to(0x8001_1100).label("function").addiu(S0, S0, 1).jr(RA).nop();
    a.pad_to(0x8001_2100).label("elsewhere").jr(RA).nop();
    let mut console = PlayStation::new(Setup::default()).unwrap();
    for (i, w) in a.finish().0.into_iter().enumerate() {
        console.bus.set_ram_word(CODE + 4 * i as u32, w);
    }
    console.cpu.jump(0x8000_0000 + CODE);
    console
}

#[test]
fn code_that_changed_runs_as_it_is_now() {
    if !Jit::supported() {
        return;
    }
    for config in [LAZY, DECODED, LINKED, UNLINKED] {
        for linked in [true, false] {
            let (mut interpreted, mut compiled) = (changing(linked), changing(linked));
            let mut jit = Jit::new(config).unwrap();
            interpreted.run_frame();
            jit.run_frame(&mut compiled);
            let sum = CALLS * (1 + (2..=20).sum::<u32>());
            assert_eq!([&interpreted, &compiled].map(|c| c.cpu.r[S0 as usize]), [sum; 2], "{config:?}, JAL: {linked}");
            assert!(interpreted.save_state() == compiled.save_state(), "{config:?}, JAL: {linked}");
            assert!(jit.stats().self_modified >= 19 || !config.compiles, "{:?}", jit.stats());
        }
    }
}

/// A program that calls a function 40 times, has it begin with another instruction and calls it again,
/// 20 times over. The first is one that the interpreter runs, and one that is compiled, in turn. It reads
/// a register for which the delay slot of the call has a load on its way.
fn beginning_with_the_interpreter() -> PlayStation {
    let mut a = Asm::new(0x8001_0000);
    a.li(S0, 0).li(S1, 20).la(T0, "function").la(S3, "others");
    a.label("round").li(S2, 40).label("call");
    a.addu(T1, S1, S2).jalr(RA, T0).lw(T1, 0, S3);
    a.mfc0(T2, 3).nop().addu(S0, S0, T2).addu(S0, S0, T1);
    a.addiu(S2, S2, -1).bne(S2, ZERO, "call").nop();
    // The two take each other's places.
    a.lw(T2, 0, T0).lw(T3, 0, S3).nop().sw(T3, 0, T0).sw(T2, 0, S3);
    a.jal("elsewhere").nop();
    a.addiu(S1, S1, -1).bne(S1, ZERO, "round").nop().label("end").b("end").nop();
    a.label("others").addu(S0, S0, T1);
    a.pad_to(0x8001_1100).label("function").mtc0(T1, 3).jr(RA).nop();
    a.pad_to(0x8001_2100).label("elsewhere").jr(RA).nop();
    let mut console = PlayStation::new(Setup::default()).unwrap();
    for (i, w) in a.finish().0.into_iter().enumerate() {
        console.bus.set_ram_word(CODE + 4 * i as u32, w);
    }
    console.cpu.jump(0x8000_0000 + CODE);
    console
}

#[test]
fn a_function_may_begin_with_the_interpreter_s_instruction() {
    if !Jit::supported() {
        return;
    }
    for config in [LAZY, DECODED, LINKED, UNLINKED] {
        let (mut interpreted, mut compiled) = (beginning_with_the_interpreter(), beginning_with_the_interpreter());
        let mut jit = Jit::new(config).unwrap();
        interpreted.run_frame();
        jit.run_frame(&mut compiled);
        assert_eq!(interpreted.cpu.r[S1 as usize], 0, "it is done");
        assert!(interpreted.save_state() == compiled.save_state(), "{config:?}");
    }
}

#[test]
fn random_programs_run_alike() {
    if !Jit::supported() {
        return;
    }
    // SEEDS=100 goes on after those, and SEEDS=17..18 runs one.
    let given = std::env::var("SEEDS").unwrap_or_else(|_| "0..60".into());
    let (first, last) = given.split_once("..").map_or((60, given.as_str()), |(a, b)| (a.parse().unwrap(), b));
    let seeds: Vec<u64> = (first..last.parse().unwrap()).collect();
    let configs = [LAZY, DECODED, LINKED, LINKED, UNLINKED];
    let stats = std::sync::Mutex::new((0, 0));
    ok_test::each(&seeds, |&seed| {
        let config = configs[seed as usize % configs.len()];
        let ran = compare(|| console(seed), config, 3).unwrap_or_else(|e| panic!("seed {seed}, {config:?}: {e}"));
        let mut stats = stats.lock().unwrap();
        *stats = (stats.0 + ran.dispatches, stats.1 + ran.interpreted);
    });
    let (dispatches, interpreted) = *stats.lock().unwrap();
    println!("{dispatches} runs of compiled code, {interpreted} instructions interpreted");
    assert!(
        dispatches > 1000 * seeds.len() as u64,
        "{dispatches} runs of compiled code, {interpreted} instructions interpreted"
    );
}

/// How many routines [`calling`] has, of so many instructions each, how many of them it calls, and for how many
/// frames these stay the same.
const ROUTINES: u32 = 900;
const LENGTH: u32 = 48;
const CALLED: u32 = 64;
const STAY: u32 = 6;

/// A program that calls the routines whose addresses are in a table over and over, between a timer's interrupts:
/// more code than a small cache has room for.
fn calling(seed: u64) -> PlayStation {
    let mut rng = Rng(seed + 1);
    let mut console = PlayStation::new(Setup::default()).unwrap();
    let mut a = Asm::new(0x8000_0080);
    a.lui(K0, 0x1F80).sw(ZERO, 0x1070, K0).lw(K0, COUNTER as i32, ZERO).nop().addiu(K0, K0, 1);
    a.sw(K0, COUNTER as i32, ZERO).mfc0(K0, 14).nop().jr(K0).rfe().pad_to(0x8000_0100);
    a.label("round").lw(T9, TABLE as i32, S0).addiu(S0, S0, 4).jalr(RA, T9).andi(S0, S0, 4 * CALLED as i32 - 4);
    a.b("round").nop();
    let mut put = |at: u32, code: Vec<u32>| {
        code.iter().enumerate().for_each(|(i, &w)| console.bus.set_ram_word(at + 4 * i as u32, w));
    };
    put(0x80, a.finish().0);
    let mut a = Asm::new(0x8000_0000 + CODE);
    for n in 0..ROUTINES {
        let end = 0x8000_0000 + CODE + 4 * LENGTH * (n + 1) - 8;
        a.addiu(V0, V0, n as i32);
        while a.here() < end {
            let [x, y, z] = [(); 3].map(|()| rng.pick(&[T0, T1, T2, T3, T4, T5, T6, T7, V0, V1]));
            let (base, at) = (rng.pick(&[S1, S1, S2, S3]), 4 * rng.below(64) as i32);
            match rng.below(12) {
                0..3 => _ = a.addu(x, y, z),
                3 => _ = a.sll(x, y, rng.below(32)),
                4..8 => _ = a.lw(x, at, base),
                8..11 => _ = a.sw(x, at, base),
                // Over the next instruction.
                _ if a.here() + 12 < end => {
                    let over = format!("{:X}", a.here());
                    a.bne(x, ZERO, &over).nop().addiu(y, y, 1).label(&over);
                }
                _ => _ = a.nop(),
            }
        }
        a.jr(RA).nop();
    }
    put(CODE, a.finish().0);
    use okps_core::cpu::exec::{Bus, Size};
    for (at, v) in [(0x1F80_1128, 0x1000 + rng.below(0x1000)), (0x1F80_1124, 0x58), (0x1F80_1074, 0x40)] {
        console.bus.write(at, Size::Word, v).unwrap();
    }
    let cpu = &mut console.cpu;
    for (r, v) in [(S1, 0x8000_0000 + DATA), (S2, 0x1F80_0000), (S3, 0xA000_0000 + DATA)] {
        cpu.r[r as usize] = v;
    }
    cpu.cop0.sr = 1 << 10 | sr::IEC;
    cpu.jump(0x8000_0100);
    console
}

/// Has [`calling`] call other routines than before every [`STAY`] frames, but for a quarter of them, and
/// changes an instruction of one.
fn call_others(frame: u32, console: &mut PlayStation) {
    use okps_core::cpu::exec::{Bus, Size};
    let mut rng = Rng(u64::from(frame / STAY + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    for i in 0..CALLED {
        let n = if i % 4 == 0 { i } else { rng.below(ROUTINES) };
        console.bus.set_ram_word(TABLE + 4 * i, 0x8000_0000 + CODE + 4 * LENGTH * n);
    }
    if frame != 0 {
        let add = 9 << 26 | V0 << 21 | V0 << 16 | frame;
        console.bus.write(CODE + 4 * LENGTH * rng.below(ROUTINES), Size::Word, add).unwrap();
    }
}

#[test]
fn code_that_makes_room_for_other_code_runs_alike() {
    if !Jit::supported() {
        return;
    }
    let runs = [(LAZY, 0, 300), (LAZY, 1, 300), (LINKED, 2, 20), (UNLINKED, 3, 20)];
    ok_test::each(&runs, |&(config, seed, frames)| {
        let config = JitConfig { cache: 4 << 20, ..config };
        let ran = compare_changing(|| calling(seed), config, frames, call_others)
            .unwrap_or_else(|e| panic!("seed {seed}, {config:?}: {e}"));
        assert!(ran.code_bytes > 5 * config.cache as u64 && ran.flushes == 0, "{config:?}: {ran:?}");
        assert!(ran.moved > 100 && ran.evicted > 1000, "{config:?}: {ran:?}");
    });
}

/// A program without loops, whose code runs once, between a timer's interrupts: it writes the status
/// register, after which an interrupt waits for an instruction, switches the cache off and on, sets
/// breakpoints on what comes soon and prints by way of the kernel.
fn running_once(seed: u64) -> PlayStation {
    let mut rng = Rng(seed + 1);
    let mut console = PlayStation::new(Setup::default()).unwrap();
    let mut put = |at: u32, code: Vec<u32>| {
        code.iter().enumerate().for_each(|(i, &w)| console.bus.set_ram_word(at + 4 * i as u32, w));
    };
    // The handlers add up where they were called from. That of breakpoints goes on without any, after the
    // instruction.
    let handler = |a: &mut Asm| _ = a.lw(K1, COUNTER as i32, ZERO).nop().addu(K1, K1, K0).sw(K1, COUNTER as i32, ZERO);
    let mut a = Asm::new(0x8000_0040);
    a.mtc0(ZERO, 7).mfc0(K0, 14).nop();
    handler(&mut a);
    a.addiu(K0, K0, 4).jr(K0).rfe();
    put(0x40, a.finish().0);
    let mut a = Asm::new(0x8000_0080);
    a.b("handler").nop().pad_to(0x8000_00A0).jr(RA).nop().pad_to(0x8000_0100).label("handler");
    a.lui(K0, 0x1F80).sw(ZERO, 0x1070, K0).mfc0(K0, 14).nop();
    handler(&mut a);
    a.jr(K0).rfe();
    put(0x80, a.finish().0);
    let mut a = Asm::new(0x8000_0000 + CODE);
    a.mfc0(S0, 12).li(S1, 0xFFFE_0000).li(S2, 0x1_E988).li(S3, 0x1_E188);
    a.li(S4, dcic::ENABLE | dcic::CODE | dcic::KERNEL | dcic::TRAP).li(S5, u32::MAX).mtc0(S5, 11);
    a.li(T1, 0x3C).li(T2, 0xA0);
    for n in 0..4000 {
        match rng.below(64) {
            0 => _ = a.sw(S3, 0x130, S1),
            1..=3 => _ = a.sw(S2, 0x130, S1),
            4 => {
                let at = a.here() + 4 * (5 + rng.below(20));
                a.li(T0, at).mtc0(T0, 3).mtc0(S4, 7);
            }
            5 => _ = a.li(A0, 0x21 + n % 64).jalr(RA, T2).nop(),
            6..=12 => _ = a.mtc0(S0, 12),
            _ => _ = a.addiu(T3, T3, n as i32),
        }
    }
    a.label("end").b("end").nop();
    put(CODE, a.finish().0);
    use okps_core::cpu::exec::{Bus, Size};
    // Timer 0 starts again and requests an interrupt each time that it comes to its target.
    for (addr, v) in [(0x1F80_1108, 150 + rng.below(100)), (0x1F80_1104, 0x58), (0x1F80_1074, 1 << 4)] {
        console.bus.write(addr, Size::Word, v).unwrap();
    }
    console.cpu.cop0.sr = 1 << 10 | sr::IEC;
    console.cpu.jump(0x8000_0000 + CODE);
    console
}

#[test]
fn code_that_runs_once_runs_alike() {
    if !Jit::supported() {
        return;
    }
    ok_test::each(&(0..16).collect::<Vec<u64>>(), |&seed| {
        let ran = compare(|| running_once(seed), LAZY, 1).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert!(ran.interpreted > 4000, "seed {seed}: {ran:?}");
    });
}

/// [`console`] with a program that does little else than read and write the GPU's registers: in each
/// segment, also those that have none, and in every size. Some of the commands request interrupts.
fn drawing(seed: u64) -> PlayStation {
    let mut console = console(seed);
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut code = Vec::new();
    while code.len() < INSNS as usize - 2 {
        let gp1 = 4 * rng.below(2);
        // Commands of small sizes, and GP1's that end them, let the next interrupt come, and set modes.
        let command = match gp1 {
            0 => rng.pick(&[0x02, 0x1F, 0x1F, 0x28, 0x60, 0x68, 0x80, 0xA0, 0xC0, 0xE1, 0xE3, 0xE4, 0xE5, 0xE6]),
            _ => rng.pick(&[0, 1, 1, 2, 2, 2, 3, 4, 5, 6, 7, 8, 0x10]),
        };
        let v = command << 24 | rng.next() & if gp1 == 0 { 0x1F_001F } else { 0xFF_FFFF };
        code.extend([0xF << 26 | 8 << 16 | v >> 16, 0xD << 26 | 8 << 21 | 8 << 16 | v & 0xFFFF]);
        for _ in 0..1 + rng.below(3) {
            let (op, align) = rng.pick(&[
                (0x23, 3),
                (0x23, 3),
                (0x2B, 3),
                (0x2B, 3),
                (0x2B, 3),
                (0x20, 0),
                (0x21, 1),
                (0x22, 0),
                (0x24, 0),
                (0x25, 1),
                (0x26, 0),
                (0x28, 0),
                (0x29, 1),
                (0x2A, 0),
                (0x2E, 0),
            ]);
            // Mostly in the segments that have the registers.
            let base = rng.pick(&[16, 16, 16, 17, 17, 17, 18, 18, 18, 19, 20]);
            let at = gp1 + if rng.one_in(2) { 0 } else { rng.below(4) & !align };
            let r = if op < 0x28 { rng.pick(&[2, 3]) } else { 8 };
            code.push(op << 26 | base << 21 | r << 16 | at);
        }
        // What was read goes into sums.
        code.extend([0, 0x21 | 9 << 21 | 2 << 16 | 9 << 11, 0x21 | 10 << 21 | 3 << 16 | 10 << 11]);
    }
    code.truncate(INSNS as usize - 2);
    code.extend([2 << 26 | CODE >> 2, 0]);
    let bus = &mut console.bus;
    code.iter().enumerate().for_each(|(i, &w)| bus.set_ram_word(CODE + 4 * i as u32, w));
    // The GPU's interrupts are let through too.
    bus.irq.mask |= 2;
    for (r, segment) in (16..).zip([0, 0x8000_0000, 0xA000_0000, 0x4000_0000, 0xC000_0000]) {
        console.cpu.r[r] = segment + 0x1F80_1810;
    }
    console
}

#[test]
fn programs_that_draw_run_alike() {
    if !Jit::supported() {
        return;
    }
    let seeds: Vec<u64> = (0..12).collect();
    ok_test::each(&seeds, |&seed| {
        let config = [LAZY, DECODED, LINKED, UNLINKED][seed as usize % 4];
        let ran = compare(|| drawing(seed), config, 3).unwrap_or_else(|e| panic!("seed {seed}, {config:?}: {e}"));
        assert!(ran.dispatches > 1000 || !config.compiles, "seed {seed}, {config:?}: {ran:?}");
    });
}

/// Registers that loops which wait compute with; the stack's is one of the bases.
const COMPUTED: [u32; 8] = [2, 3, 4, 5, 6, 8, 9, 10];

/// An instruction of a loop that waits: mostly one of a value that changes by as much in each iteration
/// as in the last, or not at all.
fn waiting(rng: &mut Rng) -> u32 {
    let [s, t, d] = [0; 3].map(|_| rng.pick(&COMPUTED));
    let three = |op: u32| op | s << 21 | t << 16 | d << 11;
    let small = rng.below(9).wrapping_sub(4);
    let disp = 4 * rng.below(6);
    match rng.below(40) {
        0..8 => 9 << 26 | t << 21 | t << 16 | small & 0xFFFF,
        8 => 8 << 26 | t << 21 | t << 16 | small & 0xFFFF,
        9..12 => 9 << 26 | s << 21 | t << 16 | rng.value() & 0xFFFF,
        12..15 => three(rng.pick(&[0x20, 0x21, 0x22, 0x23])),
        // A move.
        15 => 0x25 | s << 21 | d << 11,
        16..18 => three(rng.pick(&[0x2A, 0x2B])),
        18..20 => rng.pick(&[0xA, 0xB]) << 26 | s << 21 | t << 16 | rng.value() & 0xFFFF,
        20 => t << 16 | d << 11 | rng.below(4) << 6,
        21 => rng.pick(&[2, 3]) | t << 16 | d << 11 | rng.below(32) << 6,
        22 => three(rng.pick(&[0x24, 0x25, 0x26, 0x27, 4, 6, 7])),
        23 => 0xF << 26 | t << 16 | rng.value() & 0xFFFF,
        24..29 => 0x23 << 26 | rng.pick(&[16, 17, 18, 19, 20]) << 21 | t << 16 | disp,
        29..32 => 0x2B << 26 | rng.pick(&[16, 17, 18, 19, 20]) << 21 | t << 16 | disp,
        32 => {
            let (op, align) = rng.pick(&[(0x20, 0), (0x21, 1), (0x24, 0), (0x25, 1), (0x28, 0), (0x29, 1), (0x22, 0)]);
            op << 26 | rng.pick(&[16, 19]) << 21 | t << 16 | (disp + (rng.below(4) & !align))
        }
        // The interrupts, DMA channel 6, timers 0 to 2, the GPU and the MDEC.
        33..36 => {
            let at = rng.pick(&[0x1070u32, 0x10E8, 0x1100, 0x1110, 0x1110, 0x1114, 0x1120, 0x1814, 0x1814, 0x1824]);
            0x23 << 26 | 22 << 21 | t << 16 | at.wrapping_sub(0x1100) & 0xFFFF
        }
        _ => 0,
    }
}

/// A loop that does nothing but read a device, as programs wait for a byte of a controller or for the GPU, or one
/// that is nearly so.
fn reading(rng: &mut Rng, code: &mut Vec<u32>) {
    // The loop changes some registers in each iteration before it takes them, and has others from before it. One
    // instruction in ten or so has any.
    let (changed, kept) = COMPUTED.split_at(4);
    let count = rng.pick(kept);
    let mut done = vec![0];
    let source = |rng: &mut Rng, done: &[u32]| match rng.below(20) {
        0 => rng.pick(&COMPUTED),
        1..9 => rng.pick(kept),
        _ => rng.pick(done),
    };
    let compute = |rng: &mut Rng, done: &mut Vec<u32>| {
        let [s, t] = [0; 2].map(|_| source(rng, done));
        let d = if rng.one_in(20) { rng.pick(&COMPUTED) } else { rng.pick(changed) };
        done.push(d);
        match rng.below(5) {
            0 | 1 => 0xC << 26 | s << 21 | d << 16 | 1 << rng.below(12),
            2 => rng.pick(&[0x21, 0x23, 0x24, 0x25, 0x2B]) | s << 21 | t << 16 | d << 11,
            3 => rng.pick(&[2, 3]) | t << 16 | d << 11 | rng.below(12) << 6,
            _ => 0,
        }
    };
    if rng.one_in(2) {
        // A byte to a controller, which takes a thousand cycles.
        for (at, v) in [(0x104Eu32, 0x20 + rng.below(0x80)), (0x104A, 0x1003), (0x1040, 1)] {
            code.extend([0xD << 26 | 1 << 16 | v, 0x29 << 26 | 22 << 21 | 1 << 16 | at.wrapping_sub(0x1100) & 0xFFFF]);
        }
    }
    code.extend([9 << 26 | count << 16 | rng.below(600), 0]);
    if rng.one_in(4) {
        // A value comes to a register as the loop begins.
        code.extend([4 << 26 | 1, 0x23 << 26 | 16 << 21 | rng.pick(kept) << 16 | (4 * rng.below(6))]);
    }
    let start = code.len();
    // Before the read, after it, and after a branch out of the loop, or past some of it.
    let [first, then, last] = [rng.below(3), 1 + rng.below(4), rng.below(4)];
    let counts = if rng.one_in(2) { rng.below(first + then + last + 2) } else { u32::MAX };
    let mut n = 0;
    let mut add = |rng: &mut Rng, code: &mut Vec<u32>, done: &mut Vec<u32>| {
        let step = if rng.one_in(10) { rng.below(5).wrapping_sub(2) & 0xFFFF } else { 0xFFFF };
        code.push(if n == counts { 9 << 26 | count << 21 | count << 16 | step } else { compute(rng, done) });
        n += 1;
    };
    (0..first).for_each(|_| add(rng, code, &mut done));
    let at = rng.pick(&[0x1044u32, 0x1044, 0x1044, 0x1814, 0x1814, 0x1110, 0x1070, 0x10A8, 0x1120, 0x1824]);
    let read = rng.pick(changed);
    let op = rng.pick(&[0x23, 0x25, 0x25, 0x21, 0x24]);
    code.push(op << 26 | 22 << 21 | read << 16 | at.wrapping_sub(0x1100) & 0xFFFF);
    if !rng.one_in(10) {
        code.push(0);
    }
    done.push(read);
    (0..then).for_each(|_| add(rng, code, &mut done));
    let left = last + 3;
    let branch = |rng: &mut Rng, done: &[u32], to: u32| {
        let v = if counts != u32::MAX && rng.one_in(2) { count } else { source(rng, done) };
        rng.pick(&[4, 5, 5]) << 26 | v << 21 | to & 0xFFFF
    };
    let exits = rng.one_in(2);
    if exits {
        let to = if rng.one_in(3) { rng.below(left) } else { left + 1 };
        code.push(branch(rng, &done, to));
    }
    (0..last + 1).for_each(|_| add(rng, code, &mut done));
    let back = (start as u32).wrapping_sub(code.len() as u32 + 1);
    code.push(branch(rng, &done, back));
    add(rng, code, &mut done);
    // What comes after it leads back to it at times, in the time of the rest of an iteration or a shorter one.
    if exits && rng.one_in(2) {
        (0..rng.below(last + 2)).for_each(|_| add(rng, code, &mut done));
        let back = (start as u32).wrapping_sub(code.len() as u32 + 1) & 0xFFFF;
        code.extend([4 << 26 | back, 9 << 26 | count << 21 | count << 16 | 0xFFFF]);
    }
}

/// Programs of loops that wait, each up to the interrupt that goes on with another one, or until a value
/// ends it; three of four interrupts return. `reads`: those of [`reading`].
fn waits(seed: u64, reads: bool) -> PlayStation {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut console = PlayStation::new(Setup::default()).unwrap();
    let (mut code, mut starts) = (Vec::new(), Vec::new());
    let at = |code: &Vec<u32>| CODE + 4 * code.len() as u32;
    while code.len() < INSNS as usize {
        starts.push(0x8000_0000 + at(&code));
        for r in COMPUTED {
            let v = rng.value();
            code.extend([0xF << 26 | r << 16 | v >> 16, 0xD << 26 | r << 21 | r << 16 | v & 0xFFFF]);
        }
        for _ in 0..rng.below(4) {
            let base = rng.pick(&[16, 19]);
            code.push(0x2B << 26 | base << 21 | rng.pick(&COMPUTED) << 16 | (4 * rng.below(6)));
        }
        if rng.one_in(3) {
            // The GPU fills a part of its memory.
            for v in [0x0200_0000, 0, 0x0080_0080 + (rng.below(8) << 20)] {
                code.extend([0xF << 26 | 1 << 16 | v >> 16, 0xD << 26 | 1 << 21 | 1 << 16 | v & 0xFFFF]);
                code.push(0x2B << 26 | 22 << 21 | 1 << 16 | 0x710);
            }
        }
        if rng.one_in(3) {
            // DMA channel 4 moves blocks from the SPU, whose memory is all 0, every few hundred cycles. One
            // of them has the words that the loop reads.
            let (words, before, after) = (16 << rng.below(3), rng.below(4), rng.below(4));
            let blocks = (before + 1 + after) << 16 | words;
            let to = DATA - 4 * words * before;
            for (at, v) in [(0x10C8u32, 0), (0x10C0, to), (0x10C4, blocks), (0x10C8, 0x0100_0200)] {
                code.extend([0xF << 26 | 1 << 16 | v >> 16, 0xD << 26 | 1 << 21 | 1 << 16 | v & 0xFFFF]);
                code.push(0x2B << 26 | 22 << 21 | 1 << 16 | at.wrapping_sub(0x1100) & 0xFFFF);
            }
        }
        if reads {
            reading(&mut rng, &mut code);
            continue;
        }
        // A function, which some of the loop is, and the way past it.
        let calls = rng.one_in(3);
        let function = at(&code) + 8;
        if calls {
            let insns = rng.below(6);
            code.extend([4 << 26 | (insns + 3), 0]);
            code.extend((0..insns).map(|_| waiting(&mut rng)));
            code.extend([31 << 21 | 8, waiting(&mut rng)]);
        }
        let start = code.len() as u32;
        let most = if rng.one_in(4) { 40 } else { 9 };
        let insns = rng.below(most);
        let end = start + insns + 4;
        while (code.len() as u32) < start + insns {
            let left = end - code.len() as u32 - 1;
            let [s, t] = [0; 2].map(|_| rng.pick(&COMPUTED));
            match rng.below(12) {
                // Out of the loop, or past a few of its instructions.
                0 if left > 3 => {
                    let past = if rng.one_in(2) { left } else { 1 + rng.below(left - 3) };
                    code.push(rng.pick(&[4, 5, 6, 7]) << 26 | s << 21 | t << 16 | past);
                }
                1 if calls => code.push(3 << 26 | function >> 2),
                _ => {}
            }
            code.push(waiting(&mut rng));
        }
        let back = (start.wrapping_sub(code.len() as u32 + 1)) & 0xFFFF;
        let [s, t] = [0; 2].map(|_| rng.pick(&COMPUTED));
        code.push(match rng.below(6) {
            0 | 1 => 4 << 26 | back,
            2 | 3 => 5 << 26 | s << 21 | rng.pick(&[0, 0, t]) << 16 | back,
            4 => rng.pick(&[6, 7]) << 26 | s << 21 | back,
            _ => 1 << 26 | s << 21 | rng.pick(&[0, 1]) << 16 | back,
        });
        code.push(waiting(&mut rng));
        code.resize(code.len().max(end as usize), 0);
    }
    let mut a = Asm::new(0x8000_0080);
    a.mfc0(K0, 13).nop().andi(K0, K0, 0x7C).bne(K0, ZERO, "other").lui(K1, 0x1F80);
    a.sw(ZERO, 0x1070, K1).lw(K0, COUNTER as i32, ZERO).nop().addiu(K0, K0, 4).andi(K0, K0, 0x3FC);
    a.sw(K0, COUNTER as i32, ZERO).andi(K1, K0, 0xC).bne(K1, ZERO, "return").nop();
    a.lw(K0, TABLE as i32, K0).nop().jr(K0).rfe();
    a.label("return").mfc0(K0, 14).nop().jr(K0).rfe();
    a.label("other").mfc0(K0, 14).nop().addiu(K0, K0, 4).jr(K0).rfe();
    let bus = &mut console.bus;
    code.iter().enumerate().for_each(|(i, &w)| bus.set_ram_word(CODE + 4 * i as u32, w));
    a.finish().0.iter().enumerate().for_each(|(i, &w)| bus.set_ram_word(0x80 + 4 * i as u32, w));
    for i in 0..ENTRIES {
        bus.set_ram_word(TABLE + 4 * i, rng.pick(&starts));
    }
    for at in (0..0x40).step_by(4) {
        bus.set_ram_word(DATA + at, rng.value());
    }
    // Timer 1 counts lines. Timer 2 requests an interrupt after a few of them. The SPU gives what it has.
    use okps_core::cpu::exec::{Bus, Size};
    let every = 0x1000 + rng.below(0x8000);
    for (at, v) in [(0x1F80_1114, 0x100), (0x1F80_1128, every), (0x1F80_1124, 0x58), (0x1F80_1074, 0x40)] {
        bus.write(at, Size::Word, v).unwrap();
    }
    bus.write(0x1F80_10F0, Size::Word, 0x076D_4321).unwrap();
    bus.write(0x1F80_1DAA, Size::Half, 0x8030).unwrap();
    for (r, v) in BASES {
        console.cpu.r[r as usize] = v;
    }
    console.cpu.cop0.sr = sr::CU0 | 1 << 10 | sr::IEC;
    console.cpu.jump(starts[0]);
    console
}

#[test]
fn loops_that_wait_are_skipped_alike() {
    if !Jit::supported() {
        return;
    }
    let given = std::env::var("SEEDS").unwrap_or_else(|_| "0..96".into());
    let (first, last) = given.split_once("..").map_or((96, given.as_str()), |(a, b)| (a.parse().unwrap(), b));
    let seeds: Vec<u64> = (first..last.parse().unwrap()).collect();
    let stats = std::sync::Mutex::new((0, 0));
    ok_test::each(&seeds, |&seed| {
        let config = [LAZY, DECODED, LINKED, UNLINKED][seed as usize % 4];
        let console = || waits(seed, false);
        let ran = compare(console, config, 4).unwrap_or_else(|e| panic!("seed {seed}, {config:?}: {e}"));
        let mut stats = stats.lock().unwrap();
        *stats = (stats.0 + ran.skipped, stats.1 + ran.interpreted);
    });
    let (skipped, interpreted) = *stats.lock().unwrap();
    println!("{skipped} instructions skipped, {interpreted} interpreted");
    assert!(skipped > 100_000 * seeds.len() as u64, "{skipped} instructions skipped, {interpreted} interpreted");
}

#[test]
fn loops_that_read_a_device_are_skipped_alike() {
    if !Jit::supported() {
        return;
    }
    let seeds: Vec<u64> = (0..96).collect();
    let skipped = std::sync::atomic::AtomicU64::new(0);
    ok_test::each(&seeds, |&seed| {
        let config = [LAZY, LINKED][seed as usize % 2];
        let console = || waits(seed, true);
        let ran = compare(console, config, 4).unwrap_or_else(|e| panic!("seed {seed}, {config:?}: {e}"));
        skipped.fetch_add(ran.skipped, std::sync::atomic::Ordering::Relaxed);
    });
    let skipped = skipped.into_inner();
    println!("{skipped} instructions skipped");
    assert!(skipped > 100_000 * seeds.len() as u64, "{skipped} instructions skipped");
}

/// A program that `build` makes, with a handler of interrupts that counts frames in the word at
/// [`COUNTER`]: it goes on after its label "start", with the devices' registers in S0, until all waits in it
/// are over, and then does so again.
fn waiting_program(build: impl Fn(&mut Asm)) -> PlayStation {
    let mut console = PlayStation::new(Setup::default()).unwrap();
    let mut a = Asm::new(0x8000_0080);
    a.lui(K0, 0x1F80).sw(ZERO, 0x1070, K0).lw(K0, COUNTER as i32, ZERO).nop().addiu(K0, K0, 1);
    a.sw(K0, COUNTER as i32, ZERO).mfc0(K0, 14).nop().jr(K0).rfe();
    let handler = a.finish().0;
    let mut a = Asm::new(0x8000_0000 + CODE);
    a.li(S0, 0x1F80_1000).li(T0, 0x100).sw(T0, 0x114, S0).li(S1, 0).label("start");
    build(&mut a);
    a.addiu(S1, S1, 1).j("start").nop();
    // The functions that some of them call: one gives the word at A0; the kernel's, by a table that it is
    // the first of, whether the second word there is 1.
    a.label("read").lw(V0, 0, A0).jr(RA).nop();
    a.label("kernel").la(T0, "table").sll(T1, T1, 2).addu(T0, T0, T1).lw(T0, 0, T0).nop().jr(T0).nop();
    a.label("test").sll(T7, A0, 3).lui(T6, 0xA000).addu(V0, T6, T7).lw(T8, 0x300, V0).li(AT, 0x4000);
    a.bne(T8, AT, "not yet").mov(V1, V0).sw(ZERO, 0x300, V1).jr(RA).li(V0, 1);
    a.label("not yet").mov(V0, ZERO).jr(RA).nop();
    let test = a.here() - 11 * 4;
    a.label("table").word(test).word(test);
    let bus = &mut console.bus;
    a.finish().0.iter().enumerate().for_each(|(i, &w)| bus.set_ram_word(CODE + 4 * i as u32, w));
    handler.iter().enumerate().for_each(|(i, &w)| bus.set_ram_word(0x80 + 4 * i as u32, w));
    use okps_core::cpu::exec::{Bus, Size};
    bus.write(0x1F80_1074, Size::Word, 1).unwrap();
    console.cpu.cop0.sr = 1 << 10 | sr::IEC;
    console.cpu.r[SP as usize] = 0x801F_FF00;
    console.cpu.jump(0x8000_0000 + CODE);
    console
}

/// Something other than the program changes what ends its loop between two frames, within an iteration.
#[test]
fn loops_that_read_a_device_end_as_a_register_changes() {
    if !Jit::supported() {
        return;
    }
    let console = || {
        waiting_program(|a| {
            a.li(T1, 0).label("again").lhu(V0, 0x44, S0).nop().and(V0, V0, T1).nop().nop().beq(V0, ZERO, "again").nop();
        })
    };
    let change = |_, console: &mut PlayStation| console.cpu.r[T1 as usize] = 0xFFFF;
    for config in [LAZY, LINKED] {
        let ran = compare_changing(console, config, 40, change).unwrap_or_else(|e| panic!("{config:?}: {e}"));
        assert!(ran.skipped > 40 * 100_000, "{config:?}: {ran:?}");
    }
}

/// Events stop code without jumps at another instruction each time. It is compiled once, and not from each
/// of these on.
#[test]
fn code_that_events_stop_anywhere_is_compiled_once() {
    if !Jit::supported() {
        return;
    }
    const LONG: u64 = 960;
    let console = || waiting_program(|a| (0..LONG).for_each(|n| _ = a.addiu(T1, T1, n as i32)));
    let [first, ran] = [40, 80].map(|frames| compare(console, LAZY, frames).unwrap_or_else(|e| panic!("{e}")));
    // The program's blocks of 48 instructions, and as many for the rest: its loop and the handler.
    assert!(ran.blocks_compiled <= 2 * LONG / 48, "{ran:?}");
    // Once compiled, it goes on after the events by itself, some 270 of them a frame: hardly anything is left
    // to the dispatcher and the interpreter.
    let [dispatches, interpreted] = [ran.dispatches - first.dispatches, ran.interpreted - first.interpreted];
    assert!(dispatches < 40 * 20 && interpreted < 40 * 1000, "{first:?}, {ran:?}");
    println!("{dispatches} dispatches, {interpreted} interpreted");
}

/// [`console`] with events that come every few instructions, mostly without an interrupt: a timer comes to its
/// target, and the GPU gets a list whose end is its start, for which the processor stands still. [`go_on`] has
/// more.
fn interleaved(seed: u64) -> PlayStation {
    let mut console = console(seed);
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let bus = &mut console.bus;
    // Rectangles of sizes that take the GPU different times, with entries that have none between them.
    for n in 0..LIST_ENTRIES {
        let words = if rng.one_in(3) { 3 } else { 0 };
        let entry = [
            words << 24 | (LIST + 16 * ((n + 1) % LIST_ENTRIES)),
            0x6000_0000 | rng.below(1 << 24),
            0x10_0010,
            rng.below(24) << 16 | rng.below(24),
        ];
        entry.iter().enumerate().for_each(|(i, &w)| bus.set_ram_word(LIST + 16 * n + 4 * i as u32, w));
    }
    often(&mut console, 90 + rng.below(200));
    console
}

/// Has an event come every so many cycles: timer 0 comes to its target, which is no interrupt.
fn often(console: &mut PlayStation, cycles: u32) {
    use okps_core::cpu::exec::{Bus, Size};
    for (at, v) in [(0x1F80_1108, cycles), (0x1F80_1104, 0x58)] {
        console.bus.write(at, Size::Word, v).unwrap();
    }
}

const LIST: u32 = 0x10_0000;
const LIST_ENTRIES: u32 = 64;

/// Has [`interleaved`]'s program go on somewhere, as it may be in a loop or without interrupts, and starts its
/// list again, and a transfer from the SPU to a part of the program, a word now and then.
fn go_on(frame: u32, console: &mut PlayStation) {
    use okps_core::cpu::exec::{Bus, Size};
    let mut rng = Rng(u64::from(frame) + 1);
    let cpu = &mut console.cpu;
    for (r, v) in BASES {
        cpu.r[r as usize] = v;
    }
    cpu.cop0.sr = cpu.r[24];
    cpu.jump(0x8000_0000 + CODE + 4 * rng.below(INSNS));
    for (at, v) in [(0x1F80_1074, 0x41), (0x1F80_1814, 0x0400_0002), (0x1F80_10A0, LIST), (0x1F80_10A8, 0x0100_0401)] {
        console.bus.write(at, Size::Word, v).unwrap();
    }
    copy_from_silence(console, CODE + 4 * (64 + rng.below(INSNS - 64)), 64);
}

/// Starts a transfer of `words` words from the SPU, which are 0, to `to` and before it, a few now and then.
/// It comes to a block of code from its end, which has not run yet if the block is running.
fn copy_from_silence(console: &mut PlayStation, to: u32, words: u32) {
    use okps_core::cpu::exec::{Bus, Size};
    console.bus.write(0x1F80_1DAA, Size::Half, 0xC030).unwrap();
    for (at, v) in
        [(0x1F80_10F0, 0x0FFF_FFFF), (0x1F80_10C0, to), (0x1F80_10C4, words << 16 | 1), (0x1F80_10C8, 0x0100_0202)]
    {
        console.bus.write(at, Size::Word, v).unwrap();
    }
}

#[test]
fn events_come_between_instructions_alike() {
    if !Jit::supported() {
        return;
    }
    let seeds: Vec<u64> = (0..48).collect();
    ok_test::each(&seeds, |&seed| {
        let config = [LAZY, DECODED, LINKED, UNLINKED][seed as usize % 4];
        let ran = compare_changing(|| interleaved(seed), config, 12, go_on);
        let ran = ran.unwrap_or_else(|e| panic!("seed {seed}, {config:?}: {e}"));
        assert!(ran.stopping_blocks >= 5 || !config.compiles, "seed {seed}, {config:?}: {ran:?}");
    });
}

/// DMA changes the code ahead of the instruction before which it moves some words, in the same block at times.
/// The cache does not have that code yet: there is more than it has room for.
#[test]
fn code_that_events_change_runs_as_it_is_then() {
    if !Jit::supported() {
        return;
    }
    const LONG: u32 = 1900;
    let console = || waiting_program(|a| (0..LONG).for_each(|n| _ = a.addiu(T1, T1, n as i32)));
    let original = console();
    let code: Vec<u32> = (0..LONG).map(|n| original.bus.ram_word(CODE + 4 * n)).collect();
    // In every other frame, of which it takes a tenth. In those before, the code is compiled to stop for events.
    let change = |frame, console: &mut PlayStation| {
        if frame % 2 == 0 {
            code.iter().zip(0..).for_each(|(&w, n)| console.bus.set_ram_word(CODE + 4 * n, w));
            often(console, 100);
        } else {
            copy_from_silence(console, CODE + 4 * LONG, LONG - 0x80);
        }
    };
    let [ran, decoded] = [LAZY, DECODED]
        .map(|config| compare_changing(console, config, 60, change).unwrap_or_else(|e| panic!("{config:?}: {e}")));
    assert!(ran.self_modified > 30 * 30 && ran.stopping_blocks > 30 * 30, "{ran:?}");
    assert_eq!(decoded.blocks_compiled, 0);
}

/// Accesses to the scratchpad whose address the block itself loads, shifts or adds up are compiled as such
/// from the start: a fault takes longer than compiling a block.
#[test]
fn accesses_by_loaded_pointers_do_not_fault() {
    if !Jit::supported() {
        return;
    }
    const SCRATCHPAD: u32 = 0x1F80_0000;
    let console = || {
        let mut console = waiting_program(|a| {
            // By a pointer in RAM, which leads to one in the scratchpad; the instruction after the load of
            // that still has what the register had before;
            a.lui(A0, 0x8004).lw(A1, 0, A0).nop().lw(A2, 4, A1).sw(A2, 0x40, A0).sw(S1, 0, A2);
            // by one that arrives as a block begins;
            a.j("on").lw(A3, 8, A0).label("on").nop().sw(S1, 4, A3);
            // by indices, which would lead to RAM with the word's other bytes, or without the sign that
            // makes the scratchpad's address here.
            a.lhu(T1, 12, A0).lbu(T2, 12, A0).addu(T1, T1, A3).addu(T2, T2, A3).sw(S1, 0, T1).sw(S1, 8, T2);
            a.lb(T1, 19, A0).lh(T2, 18, A0).lui(T3, 0x1F80);
            for t in [T1, T2] {
                a.srl(t, t, 8).sll(t, t, 5).and(t, t, T3).sw(S1, 0x20, t);
            }
        });
        let words = [SCRATCHPAD + 0x100, 0, SCRATCHPAD + 0x80, 0x6080_0074, 0xF800_0000];
        words.iter().enumerate().for_each(|(i, &w)| console.bus.set_ram_word(DATA + 4 * i as u32, w));
        console.bus.arena.scratchpad_mut()[0x104..0x108].copy_from_slice(&(SCRATCHPAD + 0x200).to_le_bytes());
        console
    };
    for config in [LAZY, LINKED, UNLINKED] {
        let ran = compare(console, config, 3).unwrap_or_else(|e| panic!("{config:?}: {e}"));
        // The handler, once it is compiled, stores next to its own code, which faults.
        assert!(ran.dispatches > 0 && ran.fastmem_faults <= 1, "{config:?}: {ran:?}");
    }
}

/// The same code goes to the scratchpad, for which it is compiled, and then to RAM, also where that has code
/// next to it, and to a device, with stores and commands of the GTE under way and events between.
#[test]
fn accesses_compiled_for_the_scratchpad_go_elsewhere_too() {
    use okps_core::cpu::exec::{Bus, Size};
    if !Jit::supported() {
        return;
    }
    const TO: [u32; 7] = [
        0x1F80_0100,
        0x8000_0000 + DATA,
        0x9F80_03F0,
        0x1F80_1120,
        DATA + 0x40,
        0x8000_0000 + CODE + 0xF00,
        0xA004_0080,
    ];
    const PARTS: [&str; 5] = ["stores", "loads", "mixed", "gte", "sides"];
    let console = |cycles: u32| {
        let mut console = waiting_program(|a| {
            a.li(S2, 0x8000_0000 + DATA + 0x100).li(S3, TO.len() as u32).label("next").lw(A0, 0, S2);
            for part in PARTS {
                a.jal(part).nop();
            }
            a.addiu(S3, S3, -1).bne(S3, ZERO, "next").addiu(S2, S2, 4).b("over").nop();
            // One after the other, for which RAM has the processor wait, and by themselves.
            a.label("stores").sw(S1, 0, A0).sh(S1, 4, A0).sb(S1, 6, A0).sb(S1, 9, A0).sw(S1, 0, A0).sw(S1, 4, A0);
            (0..8).for_each(|_| _ = a.addiu(S1, S1, 0x1357));
            a.sw(S1, 0, A0).addiu(S1, S1, 1).jr(RA).sh(S1, 10, A0);
            // What comes next sees the register as it was, or not.
            a.label("loads").lw(T0, 0, A0).lb(T1, 1, A0).lbu(T2, 5, A0).lh(T3, 6, A0).lhu(T4, 4, A0).addu(S1, S1, T4);
            a.addu(S1, S1, T4).lw(A1, 8, A0).nop().addu(S1, S1, A1).jr(RA).lb(T5, 0, A0);
            // Between those of RAM, which wait for the stores before them.
            a.label("mixed").sw(S1, -4, SP).nop();
            a.addiu(SP, SP, -16).sw(T0, 0, SP).sw(S1, 4, A0).lw(T0, 0, SP).sw(T1, 4, SP).sw(T2, 0, A0).sw(T3, 8, SP);
            a.lw(T1, 0, A0).lw(T2, 4, SP).sw(T2, 8, A0).nop().sw(T3, 12, SP).lw(T3, 8, SP).jr(RA).addiu(SP, SP, 16);
            // RTPT, which takes 23 cycles, before a store of a result.
            a.label("gte").lwc2(0, 0, A0).lwc2(1, 4, A0).nop().cop2(0x28_0030).swc2(14, 8, A0).cop2(0x28_0030);
            a.sw(S1, 0, SP).swc2(24, 4, A0).swc2(25, 0, A0).cop2(0x28_0030).lw(T0, 0, SP).jr(RA).swc2(14, 4, A0);
            a.label("sides").swl(S1, 1, A0).swr(S1, 6, A0).lwl(T0, 6, A0).lwr(T0, 3, A0).nop().jr(RA).sw(T0, 8, A0);
            a.label("over");
        });
        console.cpu.cop0.sr |= sr::CU0 << 2;
        TO.iter().zip(0..).for_each(|(&to, i)| console.bus.set_ram_word(DATA + 0x100 + 4 * i, to));
        // The timer's events are interrupts, whose handler adds up where they come.
        let mut a = Asm::new(0x8000_0080);
        a.mfc0(K0, 13).lui(K1, 0x1F80).sw(ZERO, 0x1070, K1).sw(K0, COUNTER as i32, ZERO).mfc0(K0, 14).nop();
        a.addu(FP, FP, K0).jr(K0).rfe();
        a.finish().0.iter().zip(0..).for_each(|(&w, i)| console.bus.set_ram_word(0x80 + 4 * i, w));
        often(&mut console, cycles);
        console.bus.write(0x1F80_1074, Size::Word, 0x11).unwrap();
        console
    };
    for (config, cycles) in [LINKED, UNLINKED].into_iter().flat_map(|config| [97, 251, 1021].map(|n| (config, n))) {
        compare(|| console(cycles), config, 4).unwrap_or_else(|e| panic!("{cycles}, {config:?}: {e}"));
        let mut alone = console(cycles);
        alone.run_frame();
        assert_eq!(alone.bus.ram_word(COUNTER) & 0x7C, 0, "nothing of it is another exception");
    }
}

/// The stack is in a repetition of RAM, by which the program also changes its functions: one in a page whose code
/// ran before anything went there, one in a page that has none until later. Nothing of it faults but the stores
/// to code, each of whose sites does so once.
#[test]
fn programs_work_in_repetitions_of_ram() {
    if !Jit::supported() {
        return;
    }
    let console = |repetition: u32| {
        waiting_program(move |a| {
            // T5 is in a repetition that only stores go to. Enough rounds for each function to be compiled as it is
            // each time.
            a.li(T5, 0x005F_F000).li(SP, repetition + 0x1F_FF00).li(S0, 0).li(S1, 12).label("round");
            for function in ["near", "far"] {
                a.li(S2, CALLS / 4).label(&format!("call {function}")).jal(function).nop();
                a.addiu(S2, S2, -1).bne(S2, ZERO, &format!("call {function}")).nop();
                // It adds the number of the round from now on.
                a.la(T0, function).sll(T0, T0, 11).srl(T0, T0, 11).li(T2, repetition).or(T0, T0, T2);
                a.li(T1, 0x2610_0000).or(T1, T1, S1).sw(T1, 0, T0).jal("elsewhere").nop();
            }
            a.addiu(S1, S1, -1).bne(S1, ZERO, "round").nop().label("end").b("end").nop();
            for (function, at) in [("near", 0x8001_0900), ("far", 0x8001_5900), ("elsewhere", 0x8001_6900)] {
                a.pad_to(at).label(function).addiu(S0, S0, 1).addiu(SP, SP, -16).sw(RA, 4, SP).sw(S0, 8, SP);
                // Bytes, halves and the sides of words too.
                a.lhu(T3, 8, SP).sb(T3, 12, SP).swl(S0, 12, SP).lwr(T4, 5, SP).nop().addu(S0, S0, T4).sw(S0, 0, T5);
                a.lw(RA, 4, SP).nop().jr(RA).addiu(SP, SP, 16);
            }
        })
    };
    for config in [LAZY, DECODED, LINKED, UNLINKED] {
        for repetition in [0x0020_0000, 0x8040_0000, 0x8060_0000, 0xA060_0000] {
            let ran = compare(|| console(repetition), config, 6);
            let ran = ran.unwrap_or_else(|e| panic!("{repetition:X}, {config:?}: {e}"));
            assert!(ran.fastmem_faults <= 2 * 2, "{repetition:X}, {config:?}: {ran:?}");
            assert!(ran.self_modified >= 20 || !config.compiles, "{repetition:X}, {config:?}: {ran:?}");
        }
    }
}

/// Waits for the next frame, counting down from `most` in a register.
fn wait_for_a_frame(a: &mut Asm, most: u32) {
    a.lw(A0, COUNTER as i32, ZERO).li(A1, most).addiu(A0, A0, 1).b("look").li(V1, u32::MAX);
    a.label("again").addiu(A1, A1, -1).beq(A1, V1, "over").nop();
    a.label("look").lw(V0, COUNTER as i32, ZERO).nop().slt(AT, V0, A0).bne(AT, ZERO, "again").nop().label("over");
}

/// Has DMA channel 2 move 0x40 blocks of 0x10 words from the GPU's memory to RAM at [`DATA`], once the GPU
/// has filled that part with something.
fn copy_from_the_gpu(a: &mut Asm) {
    for v in [0x02FF_FFFF, 0, 0x0040_0040, 0xC000_0000, 0, 0x0020_0040] {
        a.li(T0, v).sw(T0, 0x810, S0);
    }
    a.li(T0, 0x0400_0003).sw(T0, 0x814, S0).li(T0, 0x0765_4B21).sw(T0, 0xF0, S0);
    a.li(T0, DATA).sw(T0, 0xA0, S0).li(T0, 0x0040_0010).sw(T0, 0xA4, S0).li(T0, 0x0100_0200).sw(T0, 0xA8, S0);
}

/// Has DMA channel 4 move `blocks` blocks of 0x10 words from the SPU's memory, which is all 0, to RAM at
/// `to`: one each 256 cycles.
fn copy_from_the_spu(a: &mut Asm, blocks: u32, to: u32) {
    a.li(T0, 0x8030_0000).sw(T0, 0xDA8, S0).li(T0, 0x076D_4321).sw(T0, 0xF0, S0);
    a.li(T0, to).sw(T0, 0xC0, S0).li(T0, blocks << 16 | 0x10).sw(T0, 0xC4, S0);
    a.li(T0, 0x0100_0200).sw(T0, 0xC8, S0);
}

type Build = fn(&mut Asm);

/// Compares the engines in a program that waits for `what`, and gives the part of its instructions that is
/// skipped, in percent.
fn part_skipped(what: &str, build: Build, config: JitConfig) -> u64 {
    let console = || waiting_program(build);
    let stats = compare(console, config, 6).unwrap_or_else(|e| panic!("{what}, {config:?}: {e}"));
    let mut reference = console();
    let mut insns = 0;
    while reference.bus.gpu.frames < 6 {
        reference.step();
        insns += 1;
    }
    100 * stats.skipped / insns
}

#[test]
fn programs_that_wait_are_skipped_alike() {
    if !Jit::supported() {
        return;
    }
    // What each waits for, and the part of its instructions that is skipped, in percent.
    let programs: [(&str, RangeInclusive<u64>, Build); 23] = [
        ("nothing", 99..=100, |a| _ = a.label("end").b("end").nop()),
        ("a frame, with a count in a register", 95..=100, |a| wait_for_a_frame(a, 0x10_0000)),
        ("a frame, up to a count that ends sooner", 90..=100, |a| wait_for_a_frame(a, 5000)),
        ("a frame, with a count on the stack", 95..=100, |a| {
            a.lw(A1, COUNTER as i32, ZERO).li(T8, 0x8_0000).sw(T8, 0x1C, SP).addiu(A1, A1, 1);
            a.label("again").lw(V0, 0x1C, SP).lw(T8, 0x1C, SP).nop().addiu(T9, T8, -1).bne(V0, ZERO, "look");
            a.sw(T9, 0x1C, SP).b("over").nop();
            a.label("look").lw(T0, COUNTER as i32, ZERO).nop().slt(AT, T0, A1).bne(AT, ZERO, "again").nop();
            a.label("over");
        }),
        ("a frame, with a count in the scratchpad that ends sooner", 85..=100, |a| {
            a.lw(A1, COUNTER as i32, ZERO).li(T8, 3000).lui(S2, 0x1F80).sw(T8, 0x20, S2);
            a.label("again").lw(T8, 0x20, S2).nop().addiu(T8, T8, -1).bltz(T8, "over").sw(T8, 0x20, S2);
            a.lw(T0, COUNTER as i32, ZERO).nop().beq(T0, A1, "again").nop().label("over");
        }),
        ("one of two events of the kernel", 95..=100, |a| {
            a.label("again").la(T2, "kernel").jalr(RA, T2).li(T1, 0).li(AT, 1).beq(V0, AT, "over").li(A0, 1);
            a.la(T2, "kernel").jalr(RA, T2).li(T1, 1).li(AT, 1).bne(V0, AT, "again").mov(A0, ZERO).label("over");
        }),
        ("the GPU, by a function", 35..=100, |a| {
            a.li(T0, 0x0200_0000).sw(T0, 0x810, S0).sw(ZERO, 0x810, S0).li(T0, 0x01FF_03F0).sw(T0, 0x810, S0);
            a.li(A0, 0x1F80_1814).label("again").jal("read").nop().srl(V0, V0, 26).andi(V0, V0, 1);
            a.beq(V0, ZERO, "again").nop();
        }),
        ("a DMA transfer, by the channel", 70..=100, |a| {
            copy_from_the_gpu(a);
            a.lui(T1, 0x100).label("again").lw(V0, 0xA8, S0).nop().and(V0, V0, T1).bne(V0, ZERO, "again").nop();
        }),
        ("a DMA transfer, by its last word", 80..=100, |a| {
            a.li(S2, 0x8000_0000 + DATA + 0xFFC).sw(ZERO, 0, S2);
            copy_from_the_gpu(a);
            a.label("again").lw(V0, 0, S2).nop().beq(V0, ZERO, "again").nop();
        }),
        ("lines, by timer 1", 70..=100, |a| {
            a.lw(V0, 0x110, S0).nop().addiu(V0, V0, 20).andi(A0, V0, 0xFFFF);
            a.label("again").lw(V0, 0x110, S0).lw(V1, 0x110, S0).nop().bne(V0, V1, "again").nop();
            a.bne(V0, A0, "again").nop();
        }),
        ("an interrupt that is not let through", 95..=100, |a| {
            // Timer 1 counts 200 lines.
            a.li(T0, 200).sw(T0, 0x118, S0).li(T0, 0x110).sw(ZERO, 0x70, S0).sw(T0, 0x114, S0);
            a.label("again").lw(V0, 0x70, S0).nop().andi(V0, V0, 0x20).beq(V0, ZERO, "again").nop();
        }),
        ("the MDEC", 20..=100, |a| {
            // 24 blocks that have nothing but an end each, to come out as 4 bits a dot.
            a.li(T0, 0x8000_0000).sw(T0, 0x824, S0).li(T0, 0x3000_0018).sw(T0, 0x820, S0).li(T0, 0xFE00_0400);
            for _ in 0..24 {
                a.sw(T0, 0x820, S0);
            }
            a.li(T1, 48).label("again").lw(V0, 0x824, S0).nop().bltz(V0, "again").addiu(T1, T1, -1);
            a.lw(V0, 0x820, S0).nop().bgtz(T1, "again").nop();
        }),
        ("nothing, but prints", 0..=0, |a| {
            // The kernel's function does nothing.
            a.li(T0, 0x03E0_0008).sw(T0, 0xA0, ZERO).sw(ZERO, 0xA4, ZERO);
            a.li(A0, 0x2E).label("again").li(T2, 0xA0).jalr(RA, T2).li(T1, 0x3C).b("again").nop();
        }),
        // What each iteration does differs, or does so after a while.
        ("a word that is not 0", 0..=100, |a| {
            a.li(T0, 1).li(S2, 0x8000_0000 + DATA).li(T1, 0x8000_0000 + DATA + 0x3000).sw(T0, 0, T1);
            a.label("again").lw(V0, 0, S2).addiu(S2, S2, 4).beq(V0, ZERO, "again").nop();
        }),
        ("the last of some jumps", 0..=100, |a| {
            a.la(T2, "jumps").label("again").addiu(T2, T2, 8).jr(T2).nop().label("jumps");
            (0..400).for_each(|_| _ = a.b("again").nop());
        }),
        ("a count of which a part is loaded", 0..=100, |a| {
            a.li(T7, 1500).sw(ZERO, 0x20, SP).label("again").lw(T8, 0x20, SP).nop().addiu(T8, T8, 1);
            a.sw(T8, 0x20, SP).nop().nop().lhu(V1, 0x22, SP).bne(T8, T7, "again").nop();
        }),
        ("a count of which a part is kept", 0..=100, |a| {
            a.li(T7, 0x1_0001).li(T8, 0).li(T6, 0x600_0600).label("again").addu(T8, T8, T7).nop().nop();
            a.sw(T8, 0x20, SP).sh(ZERO, 0x20, SP).bne(T8, T6, "again").nop();
        }),
        ("a count, loaded where another load overtakes it", 0..=100, |a| {
            a.li(T7, 1500).sw(ZERO, 0x20, SP).sw(ZERO, 0x24, SP).label("again").lw(T8, 0x20, SP).nop();
            a.addiu(T8, T8, 1).sw(T8, 0x20, SP).lw(V0, 0x20, SP).lw(V0, 0x24, SP).or(V1, V0, ZERO);
            a.bne(T8, T7, "again").nop();
        }),
        // Four times the count comes to 160 more than a value that grows as fast before it stays.
        ("a count, by a register that stays where it comes to", 0..=100, |a| {
            a.andi(T3, S1, 0x1F).addiu(T3, T3, 4).li(T4, 0).li(T5, 0);
            a.label("again").mov(V1, T5).addiu(T4, T4, 1).slt(AT, T4, T3).beq(AT, ZERO, "stay").nop();
            a.b("go on").addiu(T5, T5, 4).label("stay").sll(T5, T3, 2).label("go on").sll(T7, T4, 2);
            a.addiu(T6, V1, 160).bne(T6, T7, "again").nop();
        }),
        ("a count, by a word that stays what it comes to", 0..=100, |a| {
            a.andi(T3, S1, 0x1F).addiu(T3, T3, 4).li(T4, 0).sw(ZERO, 0x20, SP);
            a.label("again").lw(V1, 0x20, SP).addiu(T4, T4, 1).slt(AT, T4, T3).beq(AT, ZERO, "stay").nop();
            a.b("go on").addiu(T5, V1, 4).label("stay").sll(T5, T3, 2).label("go on").sll(T7, T4, 2);
            a.addiu(T6, V1, 160).bne(T6, T7, "again").sw(T5, 0x20, SP);
        }),
        ("a count, by what the last iteration left of it", 0..=100, |a| {
            a.li(T0, 5).sw(T0, 0x20, SP).li(T8, -20i32 as u32).label("again").lw(V1, 0x20, SP).addiu(T8, T8, 1);
            a.sw(T8, 0x20, SP).slti(AT, V1, 10).bne(AT, ZERO, "again").nop();
        }),
        ("short counts, which end within an iteration, and DMA", 0..=100, |a| {
            copy_from_the_spu(a, 0x40, DATA);
            a.li(S2, 100).label("next").andi(A1, S2, 0x1F).label("again").addiu(A1, A1, -1).bltz(A1, "over").nop();
            a.lw(V0, COUNTER as i32, ZERO).nop().b("again").addiu(V1, V0, 1);
            a.label("over").addiu(S2, S2, -1).bne(S2, ZERO, "next").nop();
        }),
        ("DMA to change code that is not cached", 0..=100, |a| {
            // The function gives 0, until its two instructions are 0, before two others.
            const FUNCTION: u32 = 0xA000_0000 + DATA + 0x800;
            a.li(T2, FUNCTION);
            for (at, v) in [(0, 0x03E0_0008), (4, 0x2402_0000), (8, 0x03E0_0008), (12, 0x2402_0001)] {
                a.li(T0, v).sw(T0, at, T2);
            }
            copy_from_the_spu(a, 5, DATA + 0x808 - 5 * 0x40);
            a.label("again").jalr(RA, T2).nop().beq(V0, ZERO, "again").nop();
        }),
    ];
    ok_test::each(&programs, |(what, skipped, build)| {
        for config in [LAZY, DECODED, LINKED, UNLINKED] {
            let part = part_skipped(what, *build, config);
            // What this saves may not be worth it to a JIT that is not eager.
            let least = if config.eager || *skipped.start() >= 85 { *skipped.start() } else { 0 };
            assert!((least..=*skipped.end()).contains(&part), "{what}, {config:?}: {part}% skipped");
        }
    });
}

/// Loops that compiled code itself skips iterations of, and some that are nearly like them. In the latter, a
/// product keeps [`programs_that_wait_are_skipped_alike`]'s way from skipping anything.
#[test]
fn programs_that_read_a_device_are_skipped_alike() {
    if !Jit::supported() {
        return;
    }
    // What each waits for, and the part of its instructions that is skipped, in percent.
    let programs: [(&str, RangeInclusive<u64>, Build); 4] = [
        ("a byte of a controller", 85..=100, |a| {
            a.li(T0, 0x88).sh(T0, 0x4E, S0).li(T0, 0x1003).sh(T0, 0x4A, S0).li(T0, 1).sb(T0, 0x40, S0);
            a.label("again").lhu(V0, 0x44, S0).nop().andi(V0, V0, 2).beq(V0, ZERO, "again").nop();
            a.lbu(V0, 0x40, S0).sh(ZERO, 0x4A, S0);
        }),
        ("the GPU, up to a count that ends sooner at times", 60..=100, |a| {
            a.li(T0, 0x0200_0000).sw(T0, 0x810, S0).sw(ZERO, 0x810, S0).li(T0, 0x01FF_03F0).sw(T0, 0x810, S0);
            a.andi(T1, S1, 0x3FF).addiu(T1, T1, 100).lui(T2, 0x400).label("again").lw(V0, 0x814, S0).nop();
            a.and(V0, V0, T2).bne(V0, ZERO, "over").addiu(T1, T1, -1).bne(T1, ZERO, "again").nop().label("over");
        }),
        // What it does instead of the rest of an iteration takes as long.
        ("a device, with something else to do", 0..=0, |a| {
            a.li(T1, 3000).label("again").lhu(V0, 0x44, S0).nop().bne(V0, ZERO, "else").nop();
            a.nop().nop().nop().b("again").nop();
            a.label("else").addiu(T1, T1, -1).mflo(T2).nop().bne(T1, ZERO, "again").nop();
        }),
        // The first iteration does not have it yet.
        ("a value that comes as the loop begins", 0..=0, |a| {
            a.li(T0, 1).sw(T0, 0x20, SP).li(T1, 0).mflo(T2).b("again").lw(T1, 0x20, SP);
            a.label("again").mov(V1, T1).lhu(V0, 0x44, S0).nop().beq(V1, ZERO, "again").nop();
        }),
    ];
    ok_test::each(&programs, |(what, skipped, build)| {
        for config in [LAZY, LINKED] {
            let part = part_skipped(what, *build, config);
            assert!(skipped.contains(&part), "{what}, {config:?}: {part}% skipped");
        }
    });
}
