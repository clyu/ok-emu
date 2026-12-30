//! The engine against the interpreter: two consoles that the same is done to, of which one has the
//! engine, must be alike whenever the Z80 has been brought up to the 68000. That does not run here:
//! its clock is moved on, by as much as the test wants the Z80 to run.

use ok_jit_x64::split_jumps;
use okmd_core::arena::{Arena, Region as Memory};
use okmd_core::cart::{Cartridge, Region};
use okmd_core::io::Pad;
use okmd_core::m68k::Bus as _;
use okmd_core::sub::ahead::PollingSkip;
use okmd_core::system::MegaDrive;
use okmd_core::watch::BusWatch;
use okmd_core::z80::{B, D, H, disassemble};

use super::*;

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u32) -> u32 {
        (self.next() >> 32) as u32 % n
    }

    fn byte(&mut self) -> u8 {
        (self.next() >> 32) as u8
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u32) as usize]
    }

    /// An address to work at: mostly in the RAM, and often at the ends of it and of what else there is.
    fn address(&mut self) -> u16 {
        let near = |rng: &mut Self, at: u16| at.wrapping_add(rng.below(7) as u16).wrapping_sub(3);
        match self.below(24) {
            0..=9 => self.below(0x2000) as u16,
            10 => 0x2000 + self.below(0x2000) as u16,
            11 => near(self, 0x2000),
            12 => near(self, 0x4000),
            13 => near(self, 0),
            14 => 0x4000 + self.below(4) as u16,
            15 => 0x6000 + self.below(0x120) as u16,
            16 => 0x7F00 + self.below(0x30) as u16,
            17 => near(self, 0x8000),
            18..=20 => 0x8000 + self.below(0x8000) as u16,
            _ => self.next() as u16,
        }
    }

    /// What the window shows: RAM, ROM, the VDP or nothing.
    fn bank(&mut self) -> u16 {
        self.pick(&[0x1FE, 0x1FF, 0x000, 0x001, 0x180, 0x140])
    }

    /// Any state of the processor, but halted, at `pc`.
    fn cpu(&mut self, pc: u16) -> Cpu {
        let mut cpu = Cpu {
            r: self.next().to_le_bytes(),
            alt: self.next().to_le_bytes(),
            ix: self.address(),
            iy: self.address(),
            sp: self.address(),
            pc,
            wz: self.next() as u16,
            i: self.byte(),
            refresh: self.byte(),
            iff1: self.below(2) == 0,
            iff2: self.below(2) == 0,
            im: self.below(3) as u8,
            ..Cpu::default()
        };
        for r in [B, D, H] {
            if self.below(4) != 0 {
                let addr = self.address();
                cpu.set_pair(r, addr);
            }
        }
        if self.below(3) == 0 {
            // For loops that end soon.
            cpu.set_pair(B, self.below(6) as u16);
        }
        cpu
    }
}

/// The two consoles, of which `b` has the engine.
struct Pair {
    a: MegaDrive,
    b: MegaDrive,
}

impl Pair {
    fn new() -> Self {
        let mut rom: Vec<u8> = (0..0x2_0000u32).map(|i| ((i * 7) >> 3) as u8).collect();
        rom[0x100..0x200].fill(b' ');
        let cart = Cartridge::parse(&rom).unwrap();
        let console = || {
            let mut md = MegaDrive::new(&cart, Some(Region::Americas), [Pad::ThreeButtons; 2]).unwrap();
            for (i, b) in md.bus.arena.region_mut(Memory::Ram).iter_mut().enumerate() {
                *b = ((i * 5) >> 2) as u8;
            }
            // Past the line after the start, for which an interrupt is requested.
            md.bus.clock += 1000;
            md.bus.events();
            md.bus.sub.reset = false;
            md
        };
        let (a, mut b) = (console(), console());
        b.bus.sub_engine = Some(Box::new(X64Z80Jit::new().unwrap()));
        Self { a, b }
    }

    /// With `code` at 0, where the Z80 starts.
    fn running(code: &[u8]) -> Self {
        let mut pair = Self::new();
        pair.both(|md| md.bus.sub.ram_mut()[..code.len()].copy_from_slice(code));
        pair
    }

    fn both(&mut self, f: impl Fn(&mut MegaDrive)) {
        f(&mut self.a);
        f(&mut self.b);
    }

    fn engine(&mut self) -> &mut X64Z80Jit {
        let engine: &mut dyn std::any::Any = self.b.bus.sub_engine.as_deref_mut().unwrap();
        engine.downcast_mut().unwrap()
    }

    fn stats(&mut self) -> Z80Stats {
        self.engine().stats()
    }

    /// Moves both on by `cycles` of the 68000 and gives how they differ.
    fn run(&mut self, cycles: u64) -> Result<(), String> {
        self.both(|md| {
            md.bus.clock += cycles;
            md.bus.events();
        });
        let (a, b) = (&self.a.bus, &self.b.bus);
        if a.sub.cpu != b.sub.cpu {
            return Err(format!("{:X?}\nvs, with the engine, {:X?}", a.sub.cpu, b.sub.cpu));
        }
        if (a.sub.time(), a.clock, a.sub.bank) != (b.sub.time(), b.clock, b.sub.bank) {
            let of = |bus: &Bus| (bus.sub.time(), bus.clock, bus.sub.bank);
            return Err(format!("time, clock and bank: {:?} vs, with the engine, {:?}", of(a), of(b)));
        }
        if a.sub.ram() != b.sub.ram() {
            let at = (0..RAM_SIZE).find(|&i| a.sub.ram()[i] != b.sub.ram()[i]).unwrap();
            let [a, b] = [a, b].map(|bus| bus.sub.ram()[at]);
            return Err(format!("RAM at ${at:04X}: ${a:02X} vs, with the engine, ${b:02X}"));
        }
        Ok(())
    }

    /// The same in `steps`, after which all of the consoles must be alike.
    #[track_caller]
    fn run_alike(&mut self, steps: impl IntoIterator<Item = u64>) {
        for (i, cycles) in steps.into_iter().enumerate() {
            if let Err(e) = self.run(cycles) {
                panic!("step {i}: {e}");
            }
        }
        self.assert_same_state();
    }

    #[track_caller]
    fn assert_same_state(&self) {
        assert!(self.a.save_state() == self.b.save_state(), "the save states differ");
    }
}

/// The code around `pc`, for a failure.
fn listing(ram: &[u8], pc: u16, count: usize) -> String {
    let mut at = pc;
    let mut line = || {
        let (text, len) = disassemble(at, &mut |a| ram[usize::from(a) % RAM_SIZE]);
        let line = format!("{at:04X}  {text}");
        at = at.wrapping_add(len);
        line
    };
    (0..count).map(|_| line()).collect::<Vec<_>>().join("\n")
}

/// Every opcode with every prefix, compiled or not, on random states, with an instruction before it that sets
/// flags or does not, and one behind it that shows whether it did.
#[test]
fn each_instruction_leaves_what_the_interpreter_does() {
    let prefixes: [&[u8]; 7] = [&[], &[0xCB], &[0xED], &[0xDD], &[0xFD], &[0xDD, 0xCB], &[0xFD, 0xCB]];
    let seeds: Vec<(u64, &[u8])> = (1..).zip(prefixes).collect();
    std::thread::scope(|s| {
        for (seed, prefix) in seeds {
            s.spawn(move || each_with(prefix, &mut Rng(seed * 0x9E37_79B9)));
        }
    });
}

fn each_with(prefix: &[u8], rng: &mut Rng) {
    let mut pair = Pair::new();
    for op in 0..=255u8 {
        for _ in 0..40 {
            let pc = if rng.below(12) == 0 { 0x1FF0 + rng.below(16) } else { rng.below(0x1FC0) } as u16;
            // or a; nop; scf; inc hl; ld a,(hl); dec (hl); di
            let mut code = vec![rng.pick(&[0xB7, 0x00, 0x37, 0x23, 0x7E, 0x35, 0xF3])];
            code.extend(prefix);
            if prefix.len() == 2 {
                code.push(rng.byte());
            }
            code.push(op);
            // The jumps that go back to the instruction, to itself and on, and operands that are addresses.
            match rng.below(4) {
                0 => code.push(rng.pick(&[0xFE, 0xFD, 0x00, 0x01, 0x7F, 0x80])),
                1 => code.extend(rng.address().to_le_bytes()),
                _ => {}
            }
            code.extend([rng.pick(&[0x37, 0x3F, 0x07, 0x00]), rng.byte(), rng.byte(), rng.byte()]);
            let (cpu, bank) = (rng.cpu(pc), rng.bank());
            pair.both(|md| {
                let ram = md.bus.sub.ram_mut();
                for (i, &b) in code.iter().enumerate() {
                    ram[(usize::from(pc) + i) % RAM_SIZE] = b;
                }
                md.bus.sub.cpu = cpu.clone();
                md.bus.sub.bank = bank;
            });
            // Compiled as if its operands had changed before, or not.
            let read = rng.below(2) == 0;
            pair.engine().read.0.fill(read);
            for step in 0..5 {
                let cycles = u64::from(rng.below(40));
                if let Err(e) = pair.run(cycles) {
                    panic!("step {step} from {cpu:X?}\nbank {bank:X}, {code:02X?}: {e}");
                }
            }
        }
        pair.assert_same_state();
    }
    let stats = pair.stats();
    assert!(stats.blocks_compiled > 5000 && stats.accesses > 1000, "{prefix:02X?}: {stats:?}");
}

/// Accesses of two bytes at the ends of the RAM and of its other appearance, and over the instruction behind,
/// at addresses known as they are compiled or not.
#[test]
fn words_are_accessed_at_the_ends_of_the_ram() {
    let mut rng = Rng(11);
    let mut pair = Pair::new();
    // ld (n),hl; ld hl,(n); ld (n),ix; ld iy,(n); ld (n),de; ld sp,(n); jp n; call n
    let with_address: [&[u8]; 8] =
        [&[0x22], &[0x2A], &[0xDD, 0x22], &[0xFD, 0x2A], &[0xED, 0x53], &[0xED, 0x7B], &[0xC3], &[0xCD]];
    // push de; pop de; push af; ex (sp),hl; ex (sp),ix; call; ret; reti; rst $38
    let on_stack: [&[u8]; 9] =
        [&[0xD5], &[0xD1], &[0xF5], &[0xE3], &[0xDD, 0xE3], &[0xCD, 0, 1], &[0xC9], &[0xED, 0x4D], &[0xFF]];
    let ops = with_address.iter().map(|&op| (op, true)).chain(on_stack.iter().map(|&op| (op, false)));
    for (op, address) in ops {
        for i in 0..160 {
            let pc = 0x1000 + rng.below(0x100) as u16;
            let behind = pc + op.len() as u16 + if address { 2 } else { 0 };
            let ends = [0x1FFD, 0x1FFE, 0x1FFF, 0x2000, 0x3FFE, 0x3FFF, 0xFFFF, 0x0000];
            let at = if rng.below(3) == 0 { behind - 1 + rng.below(6) as u16 } else { rng.pick(&ends) };
            let mut code = op.to_vec();
            if address {
                code.extend(at.to_le_bytes());
            }
            // inc a, a few times
            code.extend([0x3C; 6]);
            let mut cpu = rng.cpu(pc);
            if !address {
                cpu.sp = at;
            }
            pair.both(|md| {
                let ram = md.bus.sub.ram_mut();
                ram[usize::from(pc)..][..code.len()].copy_from_slice(&code);
                [ram[0], ram[RAM_SIZE - 1]] = [0x12, 0x34];
                md.bus.sub.cpu = cpu.clone();
            });
            pair.engine().read.0.fill(i % 2 == 0);
            for step in 0..4 {
                if let Err(e) = pair.run(rng.below(30).into()) {
                    panic!("step {step} from {cpu:X?}\n{code:02X?}: {e}");
                }
            }
        }
    }
    pair.assert_same_state();
}

/// Code without a jump goes on in another block after some time, wherever it is, and tells it if the last
/// instruction set the flags.
#[test]
fn long_code_goes_on_in_other_blocks() {
    for len in 40..110 {
        // ld a,0; inc l, `len` times; scf, whose unnamed flags are A's alone if F has just been set
        let mut code = vec![0x3E, 0x00];
        code.extend(vec![0x2C; len]);
        code.push(0x37);
        let mut pair = Pair::running(&code);
        pair.run_alike([400, 400]);
    }
    let mut pair = Pair::running(&[0x2C; RAM_SIZE]);
    pair.run_alike([500; 100]);
    let stats = pair.stats();
    // It ran some 5800 instructions.
    assert!(stats.blocks_compiled > 50 && stats.entries < 300, "{stats:?}");
}

/// `len` bytes of random code for `pc`: instructions of all kinds, of which few stop it or take it far away.
fn program(rng: &mut Rng, pc: u16, len: usize) -> Vec<u8> {
    let mut code: Vec<u8> = Vec::new();
    while code.len() < len {
        let at = pc + code.len() as u16;
        match rng.below(40) {
            // ld b,n; djnz to itself
            0 => {
                code.extend([0x06, rng.byte(), 0x10, 0xFE]);
                continue;
            }
            // ld hl,n; ld de,n; ld bc,n; ldir, lddr, ldi or ldd
            1 => {
                for op in [0x21, 0x11] {
                    let [low, high] = rng.address().to_le_bytes();
                    code.extend([op, low, high]);
                }
                code.extend([0x01, rng.below(20) as u8, 0, 0xED, rng.pick(&[0xB0, 0xB8, 0xA0, 0xA8])]);
                continue;
            }
            // ld a,(n); or a; jr z to it: waits for a byte that the 68000 may write.
            2 => {
                code.extend([0x3A, rng.byte(), 0x18, 0xB7, 0x28, 0xFA]);
                continue;
            }
            // One that changes an operand or an opcode ahead: ld (n),a, and inc (hl) after ld hl,n
            3 => {
                let [low, high] = (at + 3 + rng.below(12) as u16).to_le_bytes();
                code.extend([0x32, low, high]);
                continue;
            }
            4 => {
                let [low, high] = (at + 4 + rng.below(12) as u16).to_le_bytes();
                code.extend([0x21, low, high, 0x34]);
                continue;
            }
            // ei; im 1; ld a,n; ld i,a; im 2
            5 => code.push(0xFB),
            6 => code.extend(rng.pick(&[&[0xED, 0x56][..], &[0x3E, 0x00, 0xED, 0x47, 0xED, 0x5E], &[0xED, 0x46]])),
            _ => {}
        }
        let mut bytes = [rng.byte(), rng.byte(), rng.byte(), rng.byte()];
        match bytes[0] {
            // halt; rst
            0x76 | 0xC7 | 0xCF | 0xD7 | 0xDF | 0xE7 | 0xEF | 0xF7 | 0xFF if rng.below(8) != 0 => continue,
            // jp (hl); ld sp,hl; ld sp,n
            0xE9 | 0xF9 | 0x31 if rng.below(4) != 0 => continue,
            0xDD | 0xFD if matches!(bytes[1], 0xE9 | 0xF9) => continue,
            0xDD | 0xFD if rng.below(3) == 0 => bytes[1] = 0xCB,
            // djnz; jr
            0x10 | 0x18 | 0x20 | 0x28 | 0x30 | 0x38 => {
                let back = rng.below(4) == 0;
                bytes[1] = if back { !(rng.below(30) as u8) } else { rng.below(20) as u8 };
            }
            // jp; call
            op if op & 0xC7 == 0xC2 || op & 0xC7 == 0xC4 || matches!(op, 0xC3 | 0xCD) => {
                let to = if rng.below(12) == 0 { rng.address() } else { pc + rng.below(len as u32) as u16 };
                [bytes[1], bytes[2]] = to.to_le_bytes();
            }
            // ld (n),hl; ld hl,(n); ld (n),a; ld a,(n)
            0x22 | 0x2A | 0x32 | 0x3A => [bytes[1], bytes[2]] = rng.address().to_le_bytes(),
            // ld bc,n; ld de,n; ld hl,n
            0x01 | 0x11 | 0x21 => [bytes[1], bytes[2]] = rng.address().to_le_bytes(),
            0xED => {
                // The loads of pairs, a third.
                if rng.below(3) == 0 {
                    bytes[1] = 0x43 | (rng.below(8) as u8) << 3;
                }
                [bytes[2], bytes[3]] = rng.address().to_le_bytes();
            }
            _ => {}
        }
        let (_, len) = disassemble(0, &mut |a| bytes[usize::from(a) % 4]);
        code.extend(&bytes[..usize::from(len)]);
    }
    code.truncate(len);
    code
}

/// Something that the 68000 or the user does.
fn disturb(pair: &mut Pair, rng: &mut Rng) {
    let (at, v, any) = (rng.below(0x700), rng.byte(), rng.address());
    match rng.below(12) {
        // It takes the bus, writes to the RAM, and gives it back.
        0..=5 => pair.both(|md| {
            md.bus.write16(0xA1_1100, 0x100);
            md.bus.write8(0xA0_0000 + at, v);
            md.bus.write16(0xA1_1100, 0);
        }),
        // For longer.
        6 => {
            pair.both(|md| md.bus.write16(0xA1_1100, 0x100));
            pair.run(u64::from(rng.below(100))).unwrap();
            pair.both(|md| {
                md.bus.write8(0xA0_0000 + u32::from(any) % 0x4000, v);
                md.bus.write16(0xA1_1100, 0);
            });
        }
        7 => pair.both(|md| md.bus.sub.ram_mut()[at as usize] = v),
        8 => pair.both(|md| {
            let state = md.save_state();
            md.load_state(&state).unwrap();
        }),
        9 => pair.engine().flush(),
        // An interrupt is held off or not.
        10 => pair.both(|md| md.bus.sub.cpu.iff1 = v & 1 != 0),
        _ => pair.both(|md| {
            // It is reset, and goes on.
            md.bus.write16(0xA1_1200, 0);
            md.bus.write16(0xA1_1200, 0x100);
        }),
    }
}

/// Programs of all that there is, whose code is changed by themselves and from outside, in steps that end
/// anywhere.
#[test]
fn random_programs_run_alike() {
    std::thread::scope(|s| {
        for seed in 1..=8u64 {
            s.spawn(move || random_programs(seed, &mut Rng(seed * 0x1234_5678_9ABC)));
        }
    });
}

fn random_programs(seed: u64, rng: &mut Rng) {
    let mut pair = Pair::new();
    for number in 0..250 {
        let code = program(rng, 0, 0x600);
        let data: Vec<u8> = (0..RAM_SIZE - code.len()).map(|_| rng.byte()).collect();
        let (mut cpu, bank) = (rng.cpu(0), rng.bank());
        cpu.sp = 0x1F00 + rng.below(0x80) as u16;
        pair.both(|md| {
            let ram = md.bus.sub.ram_mut();
            ram[..code.len()].copy_from_slice(&code);
            ram[code.len()..].copy_from_slice(&data);
            md.bus.sub.cpu = cpu.clone();
            md.bus.sub.bank = bank;
        });
        let quick = rng.below(2) == 0;
        for step in 0..100 {
            if rng.below(8) == 0 {
                disturb(&mut pair, rng);
            }
            let cpu = &pair.a.bus.sub.cpu;
            if (cpu.halted || cpu.pc >= 0x600) && rng.below(4) == 0 {
                // It is back in the program.
                let (pc, sp) = (rng.below(0x600) as u16, 0x1F00 + rng.below(0x80) as u16);
                pair.both(|md| {
                    let cpu = &mut md.bus.sub.cpu;
                    (cpu.halted, cpu.pc, cpu.sp) = (false, pc, sp);
                });
            }
            let from = pair.a.bus.sub.cpu.clone();
            let ram = *pair.a.bus.sub.ram();
            // At times longer than compiled code runs at once, as after a long DMA.
            let most = if quick { 60 } else { rng.pick(&[1200, 1200, 1200, 8000]) };
            let cycles = rng.below(most);
            if let Err(e) = pair.run(cycles.into()) {
                let code = listing(&ram, from.pc, 24);
                panic!("seed {seed}, program {number}, step {step} from {from:X?}\n{code}\n{e}");
            }
        }
        pair.assert_same_state();
    }
    let stats = pair.stats();
    assert!(stats.blocks_compiled > 2000, "{stats:?}");
    assert!(stats.accesses > 5000 && stats.changes > 500 && stats.flushes > 200, "{stats:?}");
}

/// What [`Bus::skip_polling_loop`] does, event by event. Counts the events.
fn poll_by_events(
    bus: &mut Bus,
    cycles: &[u32],
    mask: u8,
    alike: impl Fn(&Arena) -> bool,
    events: &mut u64,
) -> PollingSkip {
    let frame = bus.vdp.frames;
    let (mut done, mut at) = (0, 0);
    loop {
        while bus.clock < bus.deadline {
            bus.clock += u64::from(cycles[at]);
            at = (at + 1) % cycles.len();
            done += 1;
        }
        bus.events();
        *events += 1;
        if bus.irq > mask || bus.vdp.frames != frame || !alike(&bus.arena) {
            return PollingSkip { done, at };
        }
    }
}

/// Has the 68000 of `pair` go on for `late` cycles, and then wait in a loop, event by event in `a` and at once
/// in `b`: until an eighth of its RAM, from `read` on, changes. Gives how they differ.
fn poll(pair: &mut Pair, late: u64, cycles: &[u32], mask: u8, read: usize, events: &mut u64) -> Result<(), String> {
    pair.both(|md| {
        // It takes the interrupts before it comes to the loop.
        while md.bus.irq > mask {
            md.bus.acknowledge(md.bus.irq);
        }
        md.bus.clock += late;
    });
    let memory = pair.a.bus.arena.region(Memory::Ram)[read..][..0x2000].to_vec();
    let alike = |arena: &Arena| arena.region(Memory::Ram)[read..][..0x2000] == memory;
    let skips = [
        poll_by_events(&mut pair.a.bus, cycles, mask, alike, events),
        pair.b.bus.skip_polling_loop(cycles, mask, alike),
    ];
    let seen = [&pair.a.bus, &pair.b.bus].map(|bus| (bus.clock, bus.deadline, bus.irq));
    let hits = [&mut pair.a.bus, &mut pair.b.bus].map(Bus::take_watch_hits);
    if skips[0] != skips[1] || seen[0] != seen[1] {
        return Err(format!("{skips:?}, clock, deadline and interrupt {seen:?}"));
    }
    if hits[0] != hits[1] {
        return Err(format!("the watch saw {hits:?}"));
    }
    pair.run(0)
}

/// What the Z80 may do ahead of a 68000 that waits in a loop, each of which something else depends on.
#[test]
fn programs_run_alike_ahead_of_a_loop() {
    const ROM: u16 = 0x000;
    const RAM: u16 = 0x1FE;
    const VDP: u16 = 0x180;
    const NOTHING: u16 = 0x140;
    // Those that begin so read through the window first, for events to come often: ld a,($8000)
    let after_reads = |code: &[u8]| [&[0x3A, 0x00, 0x80].repeat(20), code].concat();
    #[rustfmt::skip]
    let programs: [(&str, u16, u16, Vec<u8>); 11] = [
        // ld a,($8000); jr to it
        ("reads", ROM, 0x1F00, vec![0x3A, 0x00, 0x80, 0x18, 0xFB]),
        // ld de,$8000; ld hl,$4000; ldi; ld a,($8000); jr to the first
        ("an access that waits after one that does not", NOTHING, 0x1F00,
         vec![0x11, 0x00, 0x80, 0x21, 0x00, 0x40, 0xED, 0xA0, 0x3A, 0x00, 0x80, 0x18, 0xF3]),
        // ld hl,$8000; inc (hl); ld bc,($8000); jr to the inc
        ("two accesses in an instruction", NOTHING, 0x1F00,
         vec![0x21, 0x00, 0x80, 0x34, 0xED, 0x4B, 0x00, 0x80, 0x18, 0xF9]),
        // ld a,($8000); inc a; ld ($8000),a; jr to the first
        ("writes to the 68000's RAM", RAM, 0x1F00, vec![0x3A, 0x00, 0x80, 0x3C, 0x32, 0x00, 0x80, 0x18, 0xF7]),
        // ld a,$40; 40 times ld ($7F00),a; 4 times ld a,($8000); jp to the first
        ("more for the VDP than it takes", ROM, 0x1F00, [
            &[0x3E, 0x40][..], &[0x32, 0x00, 0x7F].repeat(40), &[0x3A, 0x00, 0x80].repeat(4), &[0xC3, 0x00, 0x00],
        ].concat()),
        // ld a,($7F04); ld ($1000),a; ld a,($7F08); ld ($1001),a; ld a,($8000); jr to the first
        ("the VDP's status and counters", ROM, 0x1F00, vec![
            0x3A, 0x04, 0x7F, 0x32, 0x00, 0x10, 0x3A, 0x08, 0x7F, 0x32, 0x01, 0x10, 0x3A, 0x00, 0x80, 0x18, 0xEF,
        ]),
        // ld hl,$1000; ld a,($8005); add a,(hl); ld (hl),a; jr to the ld a
        ("the VDP's status in the window", VDP, 0x1F00,
         vec![0x21, 0x00, 0x10, 0x3A, 0x05, 0x80, 0x86, 0x77, 0x18, 0xF9]),
        // ei; nop; di; 9 times ld a,($8000); jr to the ei; at $38 jp to it: mostly the interrupt has come some
        // time before it is taken, and what it pushes changes the RAM.
        ("interrupts with the stack in the window", RAM, 0x9000, {
            let mut code = [&[0xFB, 0x00, 0xF3][..], &[0x3A, 0x00, 0x80].repeat(9), &[0x18, 0xE0]].concat();
            code.resize(0x38, 0);
            code.extend([0xC3, 0x00, 0x00]);
            code
        }),
        // djnz to itself; call to it: the Z80 stops for the write before it goes on in the loop.
        ("calls with the stack in the window", RAM, 0x9000, after_reads(&[0x10, 0xFE, 0xCD, 0x3C, 0x00])),
        // nop three times; rst $38 to the first, whose stack goes through all of the window.
        ("a jump back that writes", NOTHING, 0xFF00, {
            let mut code = after_reads(&[0xFF]);
            code[0x38..0x3C].copy_from_slice(&[0x00, 0x00, 0x00, 0xFF]);
            code
        }),
        // ld hl,$1000; ld a,(hl); cp $80; jr c over; ld a,($8000); over: dec (hl); xor a; jr to the ld a:
        // the loop leaves the registers as they were, and reads what is outside in half of the iterations.
        ("a loop that seems to wait", NOTHING, 0x1F00, after_reads(&[
            0x21, 0x00, 0x10, 0x7E, 0xFE, 0x80, 0x38, 0x03, 0x3A, 0x00, 0x80, 0x35, 0xAF, 0x18, 0xF4,
        ])),
    ];
    for (what, bank, sp, code) in &programs {
        for compiled in [true, false] {
            let mut pair = Pair::running(code);
            if !compiled {
                pair.b.bus.sub_engine = None;
            }
            pair.both(|md| {
                (md.bus.sub.bank, md.bus.sub.cpu.sp, md.bus.sub.cpu.im) = (*bank, *sp, 1);
                // The display and the interrupts on, one in each line, and words for VRAM.
                for word in [0x8174, 0x8014, 0x8A00, 0x8C81, 0x8F02, 0x4000, 0x0000] {
                    md.bus.write16(0xC0_0004, word);
                }
            });
            let mut events = 0;
            for i in 0..1500 {
                // From a loop to the next one some cycles go by, 1 more each time. It mostly waits for the end of
                // a line, after which it shows if an event had an access that is another's.
                let mask = if i % 5 == 0 { 5 } else { 3 };
                if let Err(e) = poll(&mut pair, i % 47, &[12, 10], mask, 0, &mut events) {
                    panic!("{what}, compiled: {compiled}, wait {i}: {e}");
                }
            }
            pair.assert_same_state();
            if compiled && *what == "reads" {
                let stats = pair.stats();
                assert!(stats.entries < events / 3, "{events} events, {stats:?}");
            }
        }
    }
}

/// Programs of all that there is, which read much through the window, ahead of a 68000 that waits in a
/// loop: with compiled code and without.
#[test]
fn random_programs_run_alike_ahead_of_a_loop() {
    std::thread::scope(|s| {
        for seed in 1..=8u64 {
            s.spawn(move || random_programs_ahead(seed, &mut Rng(seed * 0x1234_5678_9ABD)));
        }
    });
}

fn random_programs_ahead(seed: u64, rng: &mut Rng) {
    let mut pair = Pair::new();
    let compiled = !seed.is_multiple_of(4);
    if !compiled {
        pair.b.bus.sub_engine = None;
    }
    let mut events = 0;
    for number in 0..25 {
        // ld a,($8000) until events come often, and some more now and then.
        let mut code = [0x3A, 0x00, 0x80].repeat(20);
        while code.len() < 0x600 {
            let len = 8 + rng.below(60) as usize;
            code.extend(program(rng, code.len() as u16, len));
            code.extend([0x3A, rng.byte(), 0x80 | rng.byte()].repeat(rng.below(4) as usize));
            // ld a,(n); ld ($1Enn),a: the VDP's status or counters, in the window or not.
            code.extend([0x3A, 4 + rng.below(6) as u8, rng.pick(&[0x7F, 0x80]), 0x32, rng.byte(), 0x1E]);
        }
        code.truncate(0x600);
        // The window shows the VDP less often: what the Z80 has it do stops it for long.
        let bank = if rng.below(3) == 0 { rng.bank() } else { rng.pick(&[0x1FE, 0x1FF, 0x000]) };
        let watched = rng.below(6) == 0;
        let mut cpu = rng.cpu(0);
        cpu.sp = 0x1F00 + rng.below(0x80) as u16;
        let registers = [
            rng.pick(&[0x8174, 0x8174, 0x8134, 0x8154]),
            rng.pick(&[0x8004, 0x8014]),
            0x8A00 | rng.below(40) as u16,
            0x8F02,
        ];
        pair.both(|md| {
            md.bus.sub.ram_mut()[..code.len()].copy_from_slice(&code);
            md.bus.sub.cpu = cpu.clone();
            md.bus.sub.bank = bank;
            // A watch tells the line at which each access is.
            md.bus
                .set_watch(watched.then(|| {
                    let mut watch = BusWatch::default();
                    watch.add(0xFF_0000, 0xFF_FFFF, true, true);
                    watch
                }))
                .unwrap();
            for register in registers {
                md.bus.write16(0xC0_0004, register);
            }
        });
        for step in 0..60 {
            if rng.below(12) == 0 {
                if compiled {
                    disturb(&mut pair, rng);
                }
                let v = rng.next() as u16;
                pair.both(|md| md.bus.write16(0xC0_0000, v));
            }
            let sub = &pair.a.bus.sub.cpu;
            if sub.halted || sub.pc >= 0x600 {
                let (pc, sp) = (rng.below(0x600) as u16, 0x1F00 + rng.below(0x80) as u16);
                pair.both(|md| {
                    let cpu = &mut md.bus.sub.cpu;
                    (cpu.halted, cpu.pc, cpu.sp) = (false, pc, sp);
                });
            }
            let cycles: Vec<u32> = (0..1 + rng.below(8)).map(|_| 4 + 2 * rng.below(14)).collect();
            let (mask, late) = (rng.pick(&[3, 3, 5, 7]), u64::from(rng.below(30)));
            let from = pair.a.bus.sub.cpu.clone();
            let done = poll(&mut pair, late, &cycles, mask, 0x2000 * rng.below(8) as usize, &mut events);
            if let Err(e) = done {
                let listing = listing(pair.a.bus.sub.ram(), from.pc, 30);
                panic!(
                    "seed {seed}, program {number}, step {step}, {cycles:?}, bank {bank:X}\n{from:X?}\n{listing}\n{e}"
                );
            }
        }
        pair.assert_same_state();
    }
    if compiled {
        // Without going past any the Z80 would stop for each, and for other reasons.
        let stats = pair.stats();
        assert!(stats.entries < events, "{events} events, {stats:?}");
    }
}

/// Compares and jumps of compiled code lie within 32 bytes of the host's code, where it caches what it
/// decoded of them.
#[test]
fn no_jump_is_split() {
    let mut rng = Rng(7);
    let mut pair = Pair::new();
    let engine = pair.engine();
    let base = engine.code.next_rx();
    let (entries, flags) = (Box::new([0; RAM_SIZE]), Box::new([false; RAM_SIZE]));
    let mut emitted = Emitted::default();
    let mut blocks = 0;
    for _ in 0..60 {
        let mut bytes = Box::new([0; RAM_SIZE]);
        let code = program(&mut rng, 0, RAM_SIZE);
        bytes.copy_from_slice(&code);
        let read = Box::new(std::array::from_fn(|_| rng.below(8) == 0));
        let mut pc = 0;
        while pc < 0x1E00 {
            let base = base + rng.below(64) as usize;
            let source = Source { bytes: &bytes, read: &read, unstable: &flags, entries: &entries };
            emit_block(&mut emitted, source, pc, base, &engine.env);
            let split = split_jumps(base as u64, &emitted.code, |_| false);
            assert!(split.is_empty(), "{}\n{}", listing(&bytes[..], pc, 24), split.join("\n"));
            blocks += usize::from(!emitted.starts.is_empty());
            pc += 1 + rng.below(24) as u16;
        }
    }
    assert!(blocks > 10_000, "{blocks}");
}

/// An operand that the program changes all the time is read as the code runs, and the code compiled once
/// or twice.
#[test]
fn an_operand_that_changes_is_read_as_the_code_runs() {
    #[rustfmt::skip]
    let code = [
        0xDD, 0x21, 0x00, 0x10, // ld   ix,$1000
        0x21, 0x0B, 0x00,       // ld   hl,$000B
        0x06, 0x40,             // ld   b,$40
        0xDD, 0x86, 0x00,       // add  a,(ix+0): its operand, at $000B
        0x34,                   // inc  (hl)
        0x07,                   // rlca
        0x10, 0xF9,             // djnz to the add
        0x18, 0xF5,             // jr   to the ld b
    ];
    let mut pair = Pair::running(&code);
    pair.run_alike((0..2000).map(|i| 100 + i % 37));
    let stats = pair.stats();
    assert_eq!(stats.changes, 1, "{stats:?}");
    assert!(stats.blocks_compiled < 20, "{stats:?}");
}

/// An opcode that it changes all the time leaves its instruction to the interpreter.
#[test]
fn an_opcode_that_changes_is_left_to_the_interpreter() {
    // inc b, or inc c; rlc b, or rrc b; set 0,(ix+0), or set 1,(ix+0)
    for changed in [&[0x04][..], &[0xCB, 0x00], &[0xDD, 0xCB, 0x00, 0xC6]] {
        let at = 6 + changed.len() as u8;
        #[rustfmt::skip]
        let start = [
            0x21, at, 0x00, // ld   hl, the last byte of `changed`
            0x7E,           // ld   a,(hl)
            0xEE, 0x08,     // xor  8
            0x77,           // ld   (hl),a
        ];
        // jr to the ld a
        let code = [&start, changed, &[0x18, !(at - 1)]].concat();
        let mut pair = Pair::running(&code);
        pair.both(|md| md.bus.sub.cpu.ix = 0x1800);
        pair.run_alike((0..2000).map(|i| 100 + i % 37));
        assert!(pair.a.bus.sub.cpu.pc < 0x10, "it does not leave the loop: {:X?}", pair.a.bus.sub.cpu);
        let stats = pair.stats();
        assert_eq!(stats.changes, u64::from(MOST_CHANGES), "{changed:02X?}: {stats:?}");
        assert!(stats.blocks_compiled < 3 * u64::from(MOST_CHANGES), "{changed:02X?}: {stats:?}");
    }
}

/// Whatever writes to the RAM has the code that is run be what it holds.
#[test]
fn code_that_changes_from_outside_is_compiled_anew() {
    // inc hl; jr to it, for which come dec hl, inc de, ...
    let write: [fn(&mut MegaDrive, u8); 4] = [
        |md, op| md.bus.sub.ram_mut()[0] = op,
        |md, op| {
            md.bus.write16(0xA1_1100, 0x100);
            md.bus.write8(0xA0_0000, op);
            md.bus.write16(0xA1_1100, 0);
        },
        // At the RAM's other appearance.
        |md, op| {
            md.bus.write16(0xA1_1100, 0x100);
            md.bus.write8(0xA0_2000, op);
            md.bus.write16(0xA1_1100, 0);
        },
        |md, op| {
            // The state of a console whose program it is.
            let state = md.save_state();
            md.bus.sub.ram_mut()[0] = op;
            let other = md.save_state();
            md.load_state(&state).unwrap();
            md.load_state(&other).unwrap();
        },
    ];
    for (i, write) in write.into_iter().enumerate() {
        let mut pair = Pair::running(&[0x23, 0x18, 0xFD]);
        for op in [0x2B, 0x13, 0x1B, 0x03] {
            pair.run_alike([300, 7, 300]);
            pair.both(|md| write(md, op));
        }
        pair.run_alike([300]);
        assert!(pair.a.bus.sub.cpu.pair(B) > 5, "way {i}: {:?}", pair.a.bus.sub.cpu);
        assert!(pair.stats().changes == 4, "way {i}: {:?}", pair.stats());
    }
}

/// Bytes that change drop the blocks that rest on them and no others, whose bytes alone stay marked: the
/// same ones as a look at every byte of every block finds.
#[test]
fn changes_drop_what_rests_on_them_alone() {
    let mut rng = Rng(11);
    let mut engine = X64Z80Jit::new().unwrap();
    let next = engine.env.next() as u64;
    let mut ram = Ram { bytes: [0; RAM_SIZE], code: [0; RAM_SIZE] };
    let (mut dropped, mut shared) = (0, 0);
    for round in 0..300 {
        if round % 10 == 0 {
            engine.flush();
            ram.code.fill(0);
            ram.bytes.copy_from_slice(&program(&mut rng, 0, RAM_SIZE));
            engine.unstable.0.fill_with(|| rng.below(16) == 0);
        }
        // From anywhere, so that blocks overlap.
        for _ in 0..60 {
            let pc = rng.below(RAM_SIZE as u32) as u16;
            if engine.ctx.entries[usize::from(pc)] == next {
                engine.find(&mut ram, pc);
            }
        }
        for _ in 0..rng.below(ANOTHER as u32 + 1) {
            ram.bytes[rng.below(RAM_SIZE as u32) as usize] = rng.byte();
        }
        let changed = |r: &Rests| ram.bytes[usize::from(r.addr)] != engine.from.0[usize::from(r.addr)];
        let (gone, kept): (Vec<_>, Vec<_>) = engine.blocks.iter().partition(|b| b.rests.iter().any(changed));
        let mut marks = [0; RAM_SIZE];
        for r in kept.iter().flat_map(|b| &b.rests) {
            marks[usize::from(r.addr)] |= if r.operand { OPERAND } else { OPCODE };
        }
        dropped += gone.len();
        shared += gone.iter().flat_map(|b| &b.rests).filter(|r| marks[usize::from(r.addr)] != 0).count();
        let kept: Vec<_> = kept.iter().map(|b| b.code.clone()).collect();

        engine.look_again(&mut ram);
        assert!(engine.blocks.iter().map(|b| &b.code).eq(&kept), "round {round}: other blocks");
        assert!(engine.marks.0[..] == marks && ram.code == marks, "round {round}: other marks");
        let mut entries = engine.ctx.entries.iter().filter(|&&e| e != next);
        assert!(
            entries.all(|e| kept.iter().any(|code| code.contains(e))),
            "round {round}: an entry of a dropped block"
        );
    }
    assert!(dropped > 500 && shared > 500, "{dropped} blocks dropped, {shared} of their bytes in others");
}

/// What takes the place of an instruction that is the interpreter's is compiled.
#[test]
fn an_instruction_in_the_place_of_one_left_is_compiled() {
    // daa; jr to it
    let mut pair = Pair::running(&[0x27, 0x18, 0xFD]);
    pair.run_alike([300; 4]);
    let before = pair.stats();
    // inc hl
    pair.both(|md| md.bus.sub.ram_mut()[0] = 0x23);
    pair.run_alike([300; 4]);
    let stats = pair.stats() - before;
    assert!(stats.blocks_compiled == 1 && stats.entries < 50, "{stats:?}");
}

/// Another program in the RAM starts anew, with nothing known of the last one.
#[test]
fn another_program_drops_all_code() {
    let mut pair = Pair::running(&[0x23; 64]);
    pair.run_alike([400]);
    let before = pair.stats();
    pair.both(|md| md.bus.sub.ram_mut()[..64].fill(0x13));
    pair.both(|md| md.bus.sub.cpu.pc = 0);
    pair.run_alike([400]);
    let stats = pair.stats() - before;
    assert_eq!((stats.changes, stats.flushes), (0, 1), "{stats:?}");
}

/// The Z80 waits for most of a frame: neither the interpreter nor compiled code runs the loops.
#[test]
fn loops_that_only_wait_are_gone_past() {
    // ld a,($1800); or a; jr z to it; inc de; ld (0),de with a byte more: another loop when that is not 0
    #[rustfmt::skip]
    let polls = [
        0x3A, 0x00, 0x18, // ld  a,($1800)
        0xB7,             // or  a
        0x28, 0xFA,       // jr  z, to the start
        0x13,             // inc de
        0xAF,             // xor a
        0x32, 0x00, 0x18, // ld  ($1800),a
        0x18, 0xF3,       // jr  to the start
    ];
    // ld b,0; djnz to itself; inc de; jr to the ld
    let counts = [0x06, 0x00, 0x10, 0xFE, 0x13, 0x18, 0xF9];
    for (code, poked) in [(&polls[..], true), (&counts, false)] {
        let mut pair = Pair::running(code);
        for step in 0..400u64 {
            if poked && step % 8 == 0 {
                pair.both(|md| md.bus.sub.ram_mut()[0x1800] = 1);
            }
            pair.run_alike([300 + step % 29]);
        }
        let turns = u64::from(pair.a.bus.sub.cpu.pair(D));
        assert!((15..=50).contains(&turns), "{turns}");
        let stats = pair.stats();
        // It is brought up 400 times. The first loop is looked at a few times when it comes to wait, while the
        // other is counted down by compiled code.
        let most = if poked { 400 + 40 * turns } else { 400 + 5 };
        assert!(stats.entries < most, "{stats:?} in {turns} turns");
    }
}

/// The loop that it waited in waits otherwise after a reset, for another value of what it reads, which
/// compiled code wrote.
#[test]
fn a_loop_waits_with_what_the_ram_has() {
    #[rustfmt::skip]
    let code = [
        0x21, 0x00, 0x18, // ld  hl,$1800
        0x7E,             // ld  a,(hl)
        0xC6, 0x10,       // add a,$10
        0x77,             // ld  (hl),a
        0x3A, 0x00, 0x18, // ld  a,($1800): the loop
        0xFE, 0x05,       // cp  5: with the flags of $10 for the next few, too
        0x3E, 0x00,       // ld  a,0
        0x20, 0xF7,       // jr  nz, to the loop
    ];
    let mut pair = Pair::running(&code);
    for _ in 0..6 {
        pair.run_alike((0..40).map(|i| 100 + i % 37));
        pair.both(|md| {
            md.bus.write16(0xA1_1200, 0);
            md.bus.write16(0xA1_1200, 0x100);
        });
    }
}

/// A loop that works is looked at now and then only, and one that waits after it did at once.
#[test]
fn loops_that_work_are_looked_at_less_and_less() {
    #[rustfmt::skip]
    let code = [
        0x13,             // inc de
        0x3A, 0x00, 0x18, // ld  a,($1800)
        0xB7,             // or  a
        0x20, 0xF9,       // jr  nz, to the inc
        0x18, 0xF8,       // jr  to the ld
    ];
    let mut pair = Pair::running(&code);
    pair.both(|md| md.bus.sub.ram_mut()[0x1800] = 1);
    pair.run_alike([100; 400]);
    let worked = pair.stats().entries;
    let turns = u64::from(pair.a.bus.sub.cpu.pair(D));
    assert!(turns > 500 && worked < 400 + turns / 4, "{worked} entries in {turns} turns");
    pair.both(|md| md.bus.sub.ram_mut()[0x1800] = 0);
    pair.run_alike([100; 400]);
    let waited = pair.stats().entries - worked;
    assert!(waited < 50, "{waited}");
}

/// A cache that is full is emptied, for the code that runs.
#[test]
fn a_full_cache_starts_anew() {
    // inc hl, everywhere
    let mut pair = Pair::running(&[0x23; RAM_SIZE]);
    pair.run_alike([500; 4]);
    let filler = vec![0x90; LARGEST];
    let engine = pair.engine();
    let before = engine.stats().flushes;
    while engine.code.remaining() >= LARGEST {
        engine.code.append(&filler);
    }
    pair.both(|md| md.bus.sub.cpu.pc = 0x1000);
    pair.run_alike([500; 20]);
    assert_eq!(pair.stats().flushes, before + 1);
}
