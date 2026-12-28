//! The JIT against the interpreter: random programs run on two consoles, one on each engine, which
//! must be alike after every frame (their whole save states). The programs work in RAM mostly, but
//! reach the scratchpad, registers and nothing too, at addresses that are no multiples of the size
//! as well, read registers that a load has not reached yet, and change their own code.

use okps_core::asm::{Asm, reg::*};
use okps_core::cpu::sr;
use okps_core::system::{PlayStation, Setup};
use okps_jit::{Jit, JitConfig, lockstep};

/// As games run it; with the most code run compiled; and with blocks that do not jump to each other
/// either, which comparing the consoles after each needs ([`lockstep`]).
const LAZY: JitConfig = JitConfig { linking: true, eager: false };
const LINKED: JitConfig = JitConfig { linking: true, eager: true };
const UNLINKED: JitConfig = JitConfig { linking: false, eager: true };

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
        // LUI and ORI that make an address, and what loads from there.
        94 => 0xF << 26 | t << 16 | rng.pick(&[0x8004, 0x0004, 0x1F80, 0xA004]),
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

/// Runs the program of `seed` for `frames` frames on both engines.
fn compare(seed: u64, config: JitConfig, frames: u32) -> Result<okps_jit::JitStats, String> {
    let (mut interpreted, mut compiled) = (console(seed), console(seed));
    let mut jit = Jit::new(config).unwrap();
    for frame in 0..frames {
        interpreted.run_frame();
        jit.run_frame(&mut compiled);
        if interpreted.save_state() != compiled.save_state() {
            return Err(format!("seed {seed}, {config:?}: the consoles differ by frame {frame}: {}", explain(seed)));
        }
    }
    Ok(jit.stats())
}

/// The first block after which the consoles differ.
fn explain(seed: u64) -> String {
    let (mut interpreted, mut compiled) = (console(seed), console(seed));
    let mut jit = Jit::new(UNLINKED).unwrap();
    for _ in 0..8 {
        if let Err(e) = lockstep::run_frame_compared(&mut interpreted, &mut compiled, &mut jit, false) {
            return e;
        }
    }
    lockstep::NOT_FOUND.to_owned()
}

/// A program that calls a function 40 times, has it add something else and calls it again, 20 times over.
/// `linked`: by JAL, from which compiled code goes on in the function itself; else by JALR, for which it
/// looks the function up.
fn changing(linked: bool) -> PlayStation {
    let mut a = Asm::new(0x8001_0000);
    a.li(S0, 0).li(S1, 20).la(T0, "function").label("round").li(S2, 40).label("call");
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
    for config in [LAZY, LINKED, UNLINKED] {
        for linked in [true, false] {
            let (mut interpreted, mut compiled) = (changing(linked), changing(linked));
            let mut jit = Jit::new(config).unwrap();
            interpreted.run_frame();
            jit.run_frame(&mut compiled);
            let sum = 40 * (1 + (2..=20).sum::<u32>());
            assert_eq!([&interpreted, &compiled].map(|c| c.cpu.r[S0 as usize]), [sum; 2], "{config:?}, JAL: {linked}");
            assert!(interpreted.save_state() == compiled.save_state(), "{config:?}, JAL: {linked}");
            assert!(jit.stats().self_modified >= 19, "{:?}", jit.stats());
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
    for config in [LAZY, LINKED, UNLINKED] {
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
    let given = std::env::var("SEEDS").unwrap_or_else(|_| "0..48".into());
    let (first, last) = given.split_once("..").map_or((48, given.as_str()), |(a, b)| (a.parse().unwrap(), b));
    let seeds: Vec<u64> = (first..last.parse().unwrap()).collect();
    let configs = [LAZY, LINKED, LINKED, UNLINKED];
    let stats = std::sync::Mutex::new((0, 0));
    ok_test::each(&seeds, |&seed| {
        let ran = compare(seed, configs[seed as usize % configs.len()], 3).unwrap_or_else(|e| panic!("{e}"));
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
