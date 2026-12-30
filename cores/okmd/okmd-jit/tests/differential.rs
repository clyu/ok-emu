//! The JIT against the interpreter: random programs run on two consoles, one on each engine, which
//! must be alike after every frame (their whole save states). The programs work in RAM mostly, but
//! reach ROM, devices and nothing too, at odd addresses as well, so that blocks leave
//! instructions to the interpreter and take exceptions. They run from ROM, and from RAM, where
//! they also change their own code.

use okmd_core::arena::Region as Memory;
use okmd_core::cart::{Cartridge, Region};
use okmd_core::io::Pad;
use okmd_core::m68k::Bus as _;
use okmd_core::m68k::decode::{Alu, Ea, Op, Size, decode};
use okmd_core::patch::RomPatch;
use okmd_core::system::MegaDrive;
use okmd_jit::frontend::{BlockEnd, compiles, decode_block, displacements};
use okmd_jit::{Jit, JitConfig, lockstep};

/// The JIT with the most code run compiled: as games run it, but that it compiles code the first
/// time it runs; and with blocks that do not jump to each other either, which comparing the
/// consoles after each needs ([`lockstep`]).
const LINKED: JitConfig = JitConfig { linking: true, eager: true };
const UNLINKED: JitConfig = JitConfig { linking: false, eager: true };

/// Where the routine of all exceptions is, which starts the next program, that of the VDP's
/// interrupts, and the table of the registers and the address that each program starts with.
const RESTART: usize = 0x200;
const INTERRUPT: usize = 0x300;
const TABLE: usize = 0x1000;
const PROGRAMS: usize = 64;
const CODE: usize = 0x2000;
const ROM: usize = 0x2_0000;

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

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }

    /// An address to work at, mostly in RAM.
    fn address(&mut self) -> u32 {
        let odd = u32::from(self.below(12) == 0);
        let at = self.next() as u32 & 0xFFFE;
        let base = match self.below(24) {
            0 => 0x0000_0000,
            1 => 0x0001_0000,
            2 => 0x0040_0000,
            3 => return 0xC0_0000 + self.below(0x20) as u32,
            4 => return 0xA0_0000 + self.below(0x4000) as u32,
            5 => return 0xA1_0000 + self.below(0x20) as u32,
            // Its upper byte is not connected.
            6 => 0x12E3_0000,
            7..=9 => 0x00FF_0000,
            _ => 0xFFFF_0000,
        };
        (base | at) + odd
    }

    fn value(&mut self) -> u32 {
        match self.below(6) {
            0 => self.pick(&[0, 1, 0x7F, 0x80, 0xFF, 0x7FFF, 0x8000, 0xFFFF, 0x7FFF_FFFF, 0x8000_0000, 0xFFFF_FFFF]),
            1 => self.below(64) as u32,
            2 => self.address(),
            _ => self.next() as u32,
        }
    }

    fn even(&mut self) -> u16 {
        let odd = self.below(40) == 0;
        self.next() as u16 & !1 | u16::from(odd)
    }

    /// The words of an address in the program's code, or in that in RAM.
    fn code_address(&mut self) -> [u16; 2] {
        let ram = self.below(3) == 0;
        let addr = if ram { 0xFFFF_0000 } else { CODE as u32 } + u32::from(self.even()) / 2;
        [(addr >> 16) as u16, addr as u16]
    }

    /// The words of an operand.
    fn operand(&mut self, ea: Ea, sz: Size, out: &mut Vec<u16>) {
        match ea {
            Ea::Disp(_) | Ea::PcDisp => out.push((self.even() as i16 >> self.below(12)) as u16),
            Ea::Index(_) | Ea::PcIndex => out.push(self.next() as u16 & 0xF8FF),
            // The lower half is ROM, the upper one RAM.
            Ea::AbsW => {
                let rom = self.below(5) == 0;
                out.push(if rom { self.even() & 0x7FFF } else { self.even() | 0x8000 });
            }
            Ea::AbsL => {
                let addr = self.address();
                out.extend([(addr >> 16) as u16, addr as u16]);
            }
            Ea::Imm => {
                let v = self.value();
                if sz == Size::L {
                    out.push((v >> 16) as u16);
                }
                out.push(v as u16);
            }
            _ => {}
        }
    }

    /// An instruction, of those that are compiled mostly.
    fn instruction(&mut self, out: &mut Vec<u16>) {
        let any = self.below(25) == 0;
        let (mut opcode, mut op);
        loop {
            opcode = self.next() as u16;
            if self.below(50) == 0 {
                // MOVE from the status register, to its lower half and to all of it, and ORI, ANDI and
                // EORI to either.
                opcode = match self.below(4) {
                    0 => self.pick(&[0x003C, 0x007C, 0x023C, 0x027C, 0x0A3C, 0x0A7C]),
                    _ => opcode & 0x3F | self.pick(&[0x40C0, 0x44C0, 0x46C0]),
                };
            }
            op = decode(opcode);
            // MOVE and branches take a third of the opcodes, and MOVEQ.
            let common = matches!(op, Op::Move { .. } | Op::Moveq { .. });
            if common && self.below(3) != 0 || matches!(op, Op::Stop | Op::Reset | Op::Illegal | Op::LineA | Op::LineF)
            {
                continue;
            }
            if any || compiles(op) {
                break;
            }
        }
        let line = opcode >> 12;
        if line == 6 && opcode & 0xFF != 0 {
            opcode &= if self.below(40) == 0 { !0 } else { !1 };
            if self.below(2) == 0 {
                // Near, and forward.
                opcode &= 0xFF1E;
            }
        }
        out.push(opcode);
        match op {
            Op::Move { sz, src, dst } => {
                self.operand(src, sz, out);
                self.operand(dst, sz, out);
            }
            Op::AluImm { sz, dst, .. } => {
                self.operand(Ea::Imm, sz, out);
                self.operand(dst, sz, out);
            }
            Op::Movea { sz, src: ea, .. }
            | Op::AluReg { sz, src: ea, .. }
            | Op::AluAddr { sz, src: ea, .. }
            | Op::AluEa { sz, dst: ea, .. }
            | Op::Quick { sz, dst: ea, .. }
            | Op::Unary { sz, ea, .. } => self.operand(ea, sz, out),
            Op::MovemStore { ea, .. } | Op::MovemLoad { ea, .. } => {
                let list = self.next() as u16 & self.next() as u16;
                out.push(list);
                self.operand(ea, Size::W, out);
            }
            Op::Bit { dn, ea, .. } => {
                if dn.is_none() {
                    out.push(self.below(40) as u16);
                }
                self.operand(ea, Size::B, out);
            }
            Op::Bcc { .. } | Op::Bsr if opcode & 0xFF == 0 => {
                let far = self.even() as i16 >> self.below(12);
                out.push(far as u16);
            }
            Op::Dbcc { .. } => {
                let back = -(self.below(16) as i16) * 2;
                out.push(back as u16);
            }
            Op::Jmp { ea } | Op::Jsr { ea } => match ea {
                Ea::AbsW => out.push(CODE as u16 + self.even() % 0x5000),
                Ea::AbsL => out.extend(self.code_address()),
                _ => self.operand(ea, Size::W, out),
            },
            Op::MoveToSr { ea: Ea::Imm } | Op::ImmSr { .. } => {
                // Mostly one that leaves the mode as it is.
                let word = self.next() as u16;
                out.push(match op {
                    _ if self.below(8) == 0 => word,
                    Op::ImmSr { op: Alu::Eor | Alu::Or, .. } => word & 0x5FFF,
                    _ => word & 0x5FFF | 0x2000,
                });
            }
            _ => {
                // What is left has an operand of a word at most.
                let words = op.words(opcode) as usize;
                for _ in 1..words {
                    let v = self.even();
                    out.push(v);
                }
            }
        }
        if self.below(50) == 0 {
            // pea ().l; move.w sr,-(a7); eori.w #,(a7); rte
            let to = self.code_address();
            let changes = if self.below(8) == 0 { 0xFFFF } else { 0x5FFF };
            out.extend([0x4879, to[0], to[1], 0x40E7, 0x0A57, self.next() as u16 & changes, 0x4E73]);
        }
        // Programs do not end by address errors alone.
        if self.below(20) == 0 {
            let r = self.below(8) as u16;
            let addr = self.address();
            out.extend([0x207C | r << 9, (addr >> 16) as u16, addr as u16]);
        }
    }

    fn code(&mut self, bytes: usize) -> Vec<u8> {
        let mut words = Vec::new();
        while words.len() * 2 < bytes {
            self.instruction(&mut words);
        }
        words.truncate(bytes / 2);
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }
}

fn put(rom: &mut [u8], at: usize, words: &[u16]) {
    for (i, w) in words.iter().enumerate() {
        rom[at + 2 * i..at + 2 * i + 2].copy_from_slice(&w.to_be_bytes());
    }
}

fn rom(rng: &mut Rng) -> Vec<u8> {
    let mut rom = vec![0; ROM];
    for vector in 0..64 {
        put(&mut rom, 4 * vector, &[0, RESTART as u16]);
    }
    put(&mut rom, 0, &[0xFFFF, 0xF000]);
    for level in [4, 6] {
        put(&mut rom, 4 * (24 + level), &[0, INTERRUPT as u16]);
    }
    // addq.w #1,($F802).w; rte
    put(&mut rom, INTERRUPT, &[0x5278, 0xF802, 0x4E73]);
    #[rustfmt::skip]
    let restart = [
        0x46FC, 0x2700,                 // move   #$2700,sr
        0x4FF8, 0xF000,                 // lea    ($F000).w,a7
        0x3038, 0xF800,                 // move.w ($F800).w,d0
        0x0640, 0x0040,                 // addi.w #$40,d0
        0x0240, (PROGRAMS as u16 - 1) << 6, // andi.w #...,d0
        0x31C0, 0xF800,                 // move.w d0,($F800).w
        0x41F8, TABLE as u16,           // lea    (TABLE).w,a0
        0xD0C0,                         // adda.w d0,a0
        0x2F28, 0x003C,                 // move.l $3C(a0),-(a7)
        0x4CD8, 0x7FFF,                 // movem.l (a0)+,d0-a6
        0x46FC, 0x2300,                 // move   #$2300,sr
        0x4E75,                         // rts
    ];
    assert!(RESTART + 2 * restart.len() <= INTERRUPT);
    put(&mut rom, RESTART, &restart);
    for program in 0..PROGRAMS {
        for r in 0..16 {
            let v = match r {
                0..8 => rng.value(),
                8..15 => rng.address(),
                _ if rng.below(2) == 0 => 0xFFFF_0000 + rng.below(0x3000) as u32 * 2,
                _ => (CODE + 2 * rng.below((ROM - CODE) as u64 / 2) as usize) as u32,
            };
            put(&mut rom, TABLE + 64 * program + 4 * r, &[(v >> 16) as u16, v as u16]);
        }
    }
    let code = rng.code(ROM - CODE);
    rom[CODE..].copy_from_slice(&code);
    rom
}

fn console(seed: u64) -> MegaDrive {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let rom = rom(&mut rng);
    let cart = Cartridge::parse(&rom).unwrap();
    let mut console = MegaDrive::new(&cart, Some(Region::Americas), [Pad::ThreeButtons; 2]).unwrap();
    let code = rng.code(0xE000);
    console.bus.arena.region_mut(Memory::Ram)[..0xE000].copy_from_slice(&code);
    if seed.is_multiple_of(2) {
        // The Z80 has the 68000 wait at the bus, reading ROM all the time: ld a,($8000); jr to it.
        console.bus.sub.ram_mut()[..5].copy_from_slice(&[0x3A, 0x00, 0x80, 0x18, 0xFB]);
        console.bus.sub.reset = false;
    }
    if !seed.is_multiple_of(3) {
        // An interrupt after every line of the picture, and one after the picture.
        for register in [0x8014, 0x8164, 0x8A00] {
            console.bus.write16(0xC0_0004, register);
        }
    }
    console
}

fn same_state(a: &MegaDrive, b: &MegaDrive) -> bool {
    a.cpu == b.cpu && a.save_state() == b.save_state()
}

/// Runs a program a block at a time, and then again with the blocks linked and as games run.
fn check(seed: u64, frames: u32) {
    let (mut reference, mut tested) = (console(seed), console(seed));
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..frames {
        if let Err(e) = lockstep::run_frame_compared(&mut reference, &mut tested, &mut jit) {
            panic!("seed {seed}, frame {frame}: {e}");
        }
        assert!(same_state(&reference, &tested), "seed {seed}, frame {frame}: {}", lockstep::NOT_FOUND);
    }
    for config in [LINKED, JitConfig::default()] {
        let mut linked = console(seed);
        let mut jit = Jit::new(config).unwrap();
        for _ in 0..frames {
            jit.run_frame(&mut linked);
        }
        assert!(same_state(&reference, &linked), "seed {seed}: {config:?} leaves another state");
    }
}

/// Checks the seeds from `first` on, as many as `OKMD_SEEDS` says; `OKMD_SEED` checks one alone.
fn check_seeds(first: u64) {
    if !Jit::supported() {
        return;
    }
    let number = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    if let Some(seed) = number("OKMD_SEED") {
        return check(seed, 2);
    }
    for seed in first..first + number("OKMD_SEEDS").unwrap_or(12) {
        check(seed, 2);
    }
}

macro_rules! seeds {
    ($($name:ident = $first:expr;)*) => {
        $(#[test]
        fn $name() {
            check_seeds($first);
        })*
    };
}

seeds! {
    random_programs_run_alike_1 = 10_000;
    random_programs_run_alike_2 = 20_000;
    random_programs_run_alike_3 = 30_000;
    random_programs_run_alike_4 = 40_000;
    random_programs_run_alike_5 = 50_000;
    random_programs_run_alike_6 = 60_000;
}

/// A console with the program `words` at [`CODE`], to run from there.
fn program(words: &[u16]) -> MegaDrive {
    let mut rom = vec![0; ROM];
    put(&mut rom, 0, &[0xFFFF, 0xF000, 0, CODE as u16]);
    put(&mut rom, CODE, words);
    let cart = Cartridge::parse(&rom).unwrap();
    MegaDrive::new(&cart, Some(Region::Americas), [Pad::ThreeButtons; 2]).unwrap()
}

/// addq.l #1,($FF1000).l; bra.s to it: a loop in linked code.
const COUNT: [u16; 4] = [0x52B9, 0x00FF, 0x1000, 0x60F8];

#[test]
fn code_is_compiled_anew_as_its_memory_changes() {
    if !Jit::supported() {
        return;
    }
    // jmp $FFFF2000
    let mut console = program(&[0x4EF9, 0xFFFF, 0x2000]);
    let ram = |words: &[u16]| words.iter().flat_map(|w| w.to_be_bytes()).collect::<Vec<u8>>();
    console.bus.arena.region_mut(Memory::Ram)[0x2000..0x2008].copy_from_slice(&ram(&COUNT));
    let mut jit = Jit::new(LINKED).unwrap();
    let count =
        |console: &MegaDrive| u32::from(console.bus.peek16(0xFF_1000)) << 16 | u32::from(console.bus.peek16(0xFF_1002));
    jit.run_frame(&mut console);
    let counted = count(&console);
    assert!(counted > 2000, "{counted} in a frame");
    assert!(jit.stats().dispatches < 1000, "{:?}", jit.stats());
    // subq instead.
    console.bus.arena.region_mut(Memory::Ram)[0x2000] = 0x53;
    jit.run_frame(&mut console);
    let left = count(&console) as i32;
    assert!(left < counted as i32 / 2, "{counted} counted down to {left}");
    assert!(jit.stats().self_modified >= 1);
}

#[test]
fn a_watch_on_the_data_and_on_the_code_leaves_the_same() {
    if !Jit::supported() {
        return;
    }
    use okmd_core::watch::BusWatch;
    let (mut a, mut b) = (program(&COUNT), program(&COUNT));
    let mut jit = Jit::new(LINKED).unwrap();
    for watched in [None, Some(0xFF_1000), Some(CODE as u32), None] {
        for console in [&mut a, &mut b] {
            let watch = watched.map(|addr| {
                let mut watch = BusWatch::default();
                watch.add(addr, addr + 3, true, true);
                watch
            });
            console.bus.set_watch(watch).unwrap();
        }
        for _ in 0..2 {
            a.run_frame();
            jit.run_frame(&mut b);
        }
        assert!(same_state(&a, &b), "watching {watched:X?}");
        assert_eq!(a.bus.take_watch_hits(), b.bus.take_watch_hits());
    }
}

#[test]
fn a_listing_shows_both_codes() {
    if !Jit::supported() {
        return;
    }
    let mut console = program(&COUNT);
    let mut jit = Jit::new(LINKED).unwrap();
    jit.run_frame(&mut console);
    let info = jit.block_info(&console, CODE as u32).unwrap();
    assert_eq!(info.guest.len(), 3, "{info:?}");
    assert!(info.guest[0].contains("addq.l"), "{info:?}");
    assert_eq!(info.dispatched, okmd_jit::Dispatched::Compiled);
    let host = info.host.unwrap();
    assert!(host.listing.iter().any(|l| l.contains("movbe")), "{host:?}");
}

#[test]
fn a_run_that_stops_inside_a_block_in_rom_goes_on_in_its_code() {
    if !Jit::supported() {
        return;
    }
    // lea ($C00008).l,a0; then a loop, in which a device's word is changed, which is the interpreter's:
    // addq.w #1,d0; not.w (a0); addq.w #1,d1; addq.w #1,d2; bra.s to the first addq
    let words = [0x41F9, 0x00C0, 0x0008, 0x5240, 0x4650, 0x5241, 0x5242, 0x60F6];
    let (first, after_change) = (CODE as u32 + 6, CODE as u32 + 10);
    let mut reference = program(&words);
    for config in [LINKED, JitConfig::default()] {
        let (mut a, mut b) = (program(&words), program(&words));
        let mut jit = Jit::new(config).unwrap();
        for frame in 0..3 {
            a.run_frame();
            jit.run_frame(&mut b);
            assert!(same_state(&a, &b), "{config:?}, frame {frame}");
        }
        let stats = jit.stats();
        assert!(stats.interpreted > 1000 && stats.inner_entries > 0, "{stats:?}");
        let info = |pc: u32| jit.block_info(&b, pc).unwrap();
        let (rest, block) = (info(after_change), info(info(after_change).inside.expect("an entry")));
        assert_eq!(block.inside, None);
        assert!(rest.guest.len() < block.guest.len() && block.guest.ends_with(&rest.guest), "{rest:?}\n{block:?}");
        assert!(rest.host.unwrap().bytes.len() < block.host.unwrap().bytes.len() / 2);
        assert_ne!(info(first).dispatched, okmd_jit::Dispatched::Nothing);
    }
    // Block by block.
    let (mut tested, mut jit) = (program(&words), Jit::new(UNLINKED).unwrap());
    for frame in 0..2 {
        if let Err(e) = lockstep::run_frame_compared(&mut reference, &mut tested, &mut jit) {
            panic!("frame {frame}: {e}");
        }
    }
}

/// `console` with a Z80 that reads ROM all the time, and is brought up every 64 cycles for that:
/// ld a,($8000); jr to it.
fn with_events_all_the_time(mut console: MegaDrive) -> MegaDrive {
    console.bus.sub.ram_mut()[..5].copy_from_slice(&[0x3A, 0x00, 0x80, 0x18, 0xFB]);
    console.bus.sub.reset = false;
    console
}

#[test]
fn a_jump_into_a_block_before_an_event_brings_its_own_addresses() {
    if !Jit::supported() {
        return;
    }
    // The block reads at a0 first, which shows it to be even, and again after an instruction that a
    // jump goes to with an odd a0 at times: an address error, whose routine starts again.
    // start: lea ($1000|$8000).w,a0; first: move.w (a0),d0; mulu.w d7,d2; again: move.w (a0),d1;
    // mulu.w d7,d2; mulu.w d7,d2; addq.w #1,d7; btst #4,d7; beq.s to first; addq.l #1,a0; bra.s to again
    let words = [0x41F8, 0x9000, 0x3010, 0xC4C7, 0x3210, 0xC4C7, 0xC4C7, 0x5247, 0x0807, 4, 0x67EE, 0x5288, 0x60EE];
    let console = || {
        let mut console = with_events_all_the_time(program(&words));
        let rom = console.bus.arena.region_mut(Memory::Rom);
        // lea ($F000).w,a7; addq.w #1,d7; addq.l #1,d6; jmp to the start
        put(rom, 0xC, &[0, RESTART as u16]);
        put(rom, RESTART, &[0x4FF8, 0xF000, 0x5247, 0x5286, 0x4EF8, CODE as u16]);
        console
    };
    let (d7, stats) = runs_alike_unskipped(console, 6);
    assert!(d7 > 1000 && stats.stopping_blocks > 0, "{d7}, {stats:?}");
}

#[test]
fn blocks_run_compiled_up_to_events_that_come_all_the_time() {
    if !Jit::supported() {
        return;
    }
    // Longer than from one event to the next, and nothing in it is the interpreter's. Flags that only
    // the last of a few instructions leaves to the branch, times that depend on data, and X:
    // lea ($1000|$8000).w,a0; then a loop: moveq #7,d0; and.w d7,d0; lsr.w d0,d1; mulu.w d7,d2;
    // move.w d0,(a0); add.w (a0),d3; roxl.w #1,d3; addx.l d3,d4; addq.w #1,d7; cmp.w d7,d4; bcs.s to a
    // swap d4 before the branch back; bra.s to the moveq
    let words = [
        0x41F8, 0x9000, 0x7007, 0xC047, 0xE069, 0xC4C7, 0x3080, 0xD650, 0xE353, 0xD983, 0x5247, 0xB847, 0x6502, 0x4844,
        0x60E6,
    ];
    let in_ram = || {
        // jmp $FF2000
        let mut console = program(&[0x4EF9, 0x00FF, 0x2000]);
        put(console.bus.arena.region_mut(Memory::Ram), 0x2000, &words);
        console
    };
    for console in [&(|| program(&words)) as &dyn Fn() -> MegaDrive, &in_ram] {
        let (_, stats) = runs_alike_unskipped(|| with_events_all_the_time(console()), 6);
        assert!(stats.stopping_blocks > 0 && stats.events > 6 * 1000, "{stats:?}");
        assert!(stats.dispatches < 100, "the code goes on after them: {stats:?}");
        assert!(stats.interpreted < 1000, "some 10,000 a frame ran compiled: {stats:?}");
    }
}

#[test]
fn code_in_ram_that_changes_is_compared_where_an_event_is_near_too() {
    if !Jit::supported() {
        return;
    }
    // Over and over, at $FF2000: mulu.w d7,d2 twice; addq.w #1,d7; rts. Then the same with abcd d0,d1
    // first, which is the interpreter's, with addq.w #2 for the one, and with ABCD again.
    let mut start = Vec::new();
    for [first, quick] in [[0xC4C7, 0x5247], [0xC300, 0x5247], [0xC4C7, 0x5447], [0xC300, 0x5447]] {
        // move.l #,($FF2000).l; move.l #,($FF2004).l; jsr $FF2000
        start.extend([0x23FC, first, 0xC4C7, 0x00FF, 0x2000, 0x23FC, quick, 0x4E75, 0x00FF, 0x2004]);
        start.extend([0x4EB9, 0x00FF, 0x2000]);
    }
    start.extend([0x4EF8, CODE as u16]);
    let (sum, stats) = runs_alike_unskipped(|| with_events_all_the_time(program(&start)), 1);
    assert!(sum > 100 && stats.self_modified > 0, "{sum}, {stats:?}");
}

#[test]
fn interrupts_come_between_the_same_instructions_of_compiled_code() {
    if !Jit::supported() {
        return;
    }
    // An interrupt after every line of the picture, one after the picture, and those of levels above
    // `mask`. Then a loop: addq.w #1,d7; mulu.w d7,d2; add.l d2,d6; bcs.s to the next; bra.s to the addq
    let words = |mask: u16| {
        let mut words = Vec::new();
        for register in [0x8014, 0x8164, 0x8A00] {
            words.extend([0x33FC, register, 0x00C0, 0x0004]);
        }
        words.extend([0x46FC, 0x2000 | mask << 8, 0x5247, 0xC4C7, 0xDC82, 0x6500, 0x0002, 0x60F4]);
        words
    };
    let console = |mask| {
        let mut console = program(&words(mask));
        let rom = console.bus.arena.region_mut(Memory::Rom);
        for level in [4, 6] {
            put(rom, 4 * (24 + level), &[0, INTERRUPT as u16]);
        }
        // Where the loop was goes into the sum that decides on its branch: add.l $2(a7),d6; rte
        put(rom, INTERRUPT, &[0xDCAF, 0x0002, 0x4E73]);
        console
    };
    for (mask, least) in [(0, 6 * 224), (4, 6), (6, 0)] {
        let (d7, stats) = runs_alike_unskipped(|| console(mask), 6);
        assert!(d7 > 1000 && stats.events > 6 * 224, "{mask}: {d7}, {stats:?}");
        // The loop is left for the interrupts, and to end a frame.
        assert!((least..2 * least + 200).contains(&stats.dispatches), "{mask}: {stats:?}");
    }
}

#[test]
fn new_code_that_stops_waits_for_the_interrupt() {
    if !Jit::supported() {
        return;
    }
    // An interrupt after every line of the picture; move.w #$2000,sr
    let mut words = Vec::new();
    for register in [0x8014, 0x8164, 0x8A00] {
        words.extend([0x33FC, register, 0x00C0, 0x0004]);
    }
    words.extend([0x46FC, 0x2000]);
    // 300 times, each elsewhere and at another time before the interrupt: nops; stop #$2000; then when
    // that was goes into a sum: move.w ($C00008).l,d0; add.w d0,d7
    for n in 0..300 {
        words.extend(vec![0x4E71; n * 5 % 97]);
        words.extend([0x4E72, 0x2000, 0x3039, 0x00C0, 0x0008, 0xDE40]);
    }
    words.push(0x60FE);
    let console = || {
        let mut console = program(&words);
        let rom = console.bus.arena.region_mut(Memory::Rom);
        for level in [4, 6] {
            put(rom, 4 * (24 + level), &[0, INTERRUPT as u16]);
        }
        put(rom, INTERRUPT, &[0x4E73]);
        console
    };
    let (d7, stats) = runs_alike_unskipped(console, 3);
    assert!(d7 != 0 && stats.interpreted > 300 * 40, "{d7}, {stats:?}");
}

/// A console whose program changes the status register in 48 ways that `rng` chooses, again and
/// again, with interrupts waiting, and writes down what it finds and what each exception does.
fn with_changes_of_the_status(rng: &mut Rng) -> MegaDrive {
    let mut words = Vec::new();
    // An interrupt after every line of the picture, and one after the picture.
    for register in [0x8014, 0x8164, 0x8A00] {
        words.extend([0x33FC, register, 0x00C0, 0x0004]);
    }
    let again = words.len();
    // lea ($FF0000).l,a1
    words.extend([0x43F9, 0x00FF, 0x0000]);
    for _ in 0..48 {
        // A status of supervisor mode mostly.
        let mut status = || {
            let other = rng.pick(&[0, 0, 0, 0, 0x2000, 0x8000]);
            (0x2000 | rng.next() as u16 & 0x071F) ^ other
        };
        let (new, before) = (status(), status() & 0x071F | 0x2000);
        // move.w #$2700,sr; a line passes, or less: moveq #,d6; dbra d6,*; move.w #`new`,d0;
        // move.w #`before`,sr, which brings the interrupts above its mask
        words.extend([0x46FC, 0x2700, 0x7C00 | rng.pick(&[2, 60]), 0x51CE, 0xFFFE, 0x303C, new, 0x46FC, before]);
        // Of ANDI and EORI all bits may matter.
        let any = rng.next() as u16 & 0xA71F;
        match rng.below(6) {
            0 => words.extend([0x46FC, new]),                           // move.w #,sr
            1 => words.push(0x46C0),                                    // move.w d0,sr
            2 => words.extend([0x027C, any | rng.pick(&[0, 0x2000])]),  // andi.w #,sr
            3 => words.extend([0x007C, new & rng.pick(&[0x271F, !0])]), // ori.w #,sr
            4 => words.extend([0x0A7C, any & rng.pick(&[0x071F, !0])]), // eori.w #,sr
            _ => {
                // pea to after it; move.w d0,-(a7); rte
                let next = (CODE + 2 * words.len() + 10) as u16;
                words.extend([0x4879, 0, next, 0x3F00, 0x4E73]);
            }
        }
        // Flags that nothing sees but an interrupt: add.w d1,d1; move.w sr,(a1)+; addq.w #1,d7
        words.extend([0xD241, 0x40D9, 0x5247]);
    }
    let back = 2 * (again as i16 - words.len() as i16 - 1);
    words.extend([0x6000, back as u16]);
    let mut console = program(&words);
    let rom = console.bus.arena.region_mut(Memory::Rom);
    // move.w (a7),(a1)+; move.l $2(a7),(a1)+; then for the instruction to run again in supervisor
    // mode move.w #$2700,(a7), or for no more trace andi.w #$7FFF,(a7); rte
    for (vector, change) in [(8, &[0x3EBC, 0x2700][..]), (9, &[0x0257, 0x7FFF]), (28, &[]), (30, &[])] {
        let at = INTERRUPT + 16 * (vector - 8);
        put(rom, 4 * vector, &[0, at as u16]);
        put(rom, at, &[&[0x32D7, 0x22EF, 0x0002], change, &[0x4E73]].concat());
    }
    console
}

#[test]
fn the_status_register_changes_as_with_the_interpreter() {
    if !Jit::supported() {
        return;
    }
    for seed in 1..=16 {
        let console = || with_changes_of_the_status(&mut Rng(seed));
        let (d7, _) = runs_alike_unskipped(console, 4);
        assert!(d7 > 4 * 48, "seed {seed}: {d7}");
    }
}

#[test]
fn a_jump_into_a_block_brings_its_own_addresses() {
    if !Jit::supported() {
        return;
    }
    // With a0, and with a3, which has no register of the host: the block reads at the even address in
    // it, and a jump goes to the second read with an odd one, an address error, whose routine starts
    // again.
    // start: lea ($1000|$8000).w,a0; move.w (a0),d0; mulu.w d7,d2; again: move.w (a0),d1; addq.w #1,d7;
    // addq.l #1,a0; bra.s to again
    for r in [0, 3] {
        let words = [0x41F8 | r << 9, 0x9000, 0x3010 | r, 0xC4C7, 0x3210 | r, 0x5247, 0x5288 | r, 0x60F8];
        let console = || {
            let mut console = program(&words);
            let rom = console.bus.arena.region_mut(Memory::Rom);
            // lea ($F000).w,a7; addq.w #1,d7; jmp to the start
            put(rom, 0xC, &[0, RESTART as u16]);
            put(rom, RESTART, &[0x4FF8, 0xF000, 0x5247, 0x4EF8, CODE as u16]);
            console
        };
        let (d7, stats) = runs_alike_unskipped(console, 2);
        assert!(d7 > 1000 && stats.inner_entries > 0, "a{r}: {d7}, {stats:?}");
    }
}

#[test]
fn a_jump_into_a_block_brings_its_own_flags() {
    if !Jit::supported() {
        return;
    }
    // A shift leaves V 0, and a jump goes to the instruction after it, which looks at V, with V 1:
    // lsr.w #1,d0; svs d1; add.b d1,d2; bchg #0,d4; beq.s to the shift;
    // move.w #$7FFF,d3; addq.w #1,d3; bra.s to the svs
    let words = [0xE248, 0x59C1, 0xD401, 0x0844, 0, 0x67F4, 0x363C, 0x7FFF, 0x5243, 0x60EE];
    for config in [LINKED, UNLINKED, JitConfig::default()] {
        let (mut a, mut b) = (program(&words), program(&words));
        let mut jit = Jit::new(config).unwrap();
        for frame in 0..2 {
            a.run_frame();
            jit.run_frame(&mut b);
            assert!(same_state(&a, &b), "{config:?}, frame {frame}");
        }
        assert!(jit.stats().blocks_compiled > 1, "{:?}", jit.stats());
    }
}

/// A console with the display and the vertical interrupt on, whose routine changes a byte of RAM
/// that the program waits for.
///
/// The program: move.w #$8174,($C00004).l; move.w #$2000,sr; then forever clr.b ($1000).w; the
/// loop `wait`; addq.w #1,d7; bra.w to the clr. The routine: addq.b #1,($1000).w; rte.
fn waiting(wait: &[u16], sub: &[u8]) -> MegaDrive {
    let mut words = vec![0x33FC, 0x8174, 0x00C0, 0x0004, 0x46FC, 0x2000];
    let again = words.len();
    words.extend([0x4238, 0x1000 | 0x8000]);
    words.extend(wait);
    words.push(0x5247);
    let back = 2 * (again as i16 - words.len() as i16 - 1);
    words.extend([0x6000, back as u16]);
    let mut console = program(&words);
    let rom = console.bus.arena.region_mut(Memory::Rom);
    put(rom, 0x78, &[0, RESTART as u16]);
    put(rom, RESTART, &[0x5238, 0x1000 | 0x8000, 0x4E73]);
    console.bus.sub.ram_mut()[..sub.len()].copy_from_slice(sub);
    console.bus.sub.reset = sub.is_empty();
    console
}

/// tst.b ($9000).w; beq.s to it.
const WAIT: [u16; 3] = [0x4A38, 0x9000, 0x67FA];

/// Runs `console` with the interpreter and with the JIT in all ways, for `frames`, and gives d7 and
/// what the JIT did as games run it, which skips iterations of polling loops.
fn runs_alike(console: impl Fn() -> MegaDrive, frames: usize) -> (u32, okmd_jit::JitStats) {
    let (waited, stats) = runs_alike_unskipped(console, frames);
    assert!(stats.skipped > 0, "{stats:?}");
    (waited, stats)
}

/// The same for loops of which it need not skip any.
fn runs_alike_unskipped(console: impl Fn() -> MegaDrive, frames: usize) -> (u32, okmd_jit::JitStats) {
    let (mut reference, mut tested) = (console(), console());
    let mut jit = Jit::new(UNLINKED).unwrap();
    for frame in 0..frames {
        if let Err(e) = lockstep::run_frame_compared(&mut reference, &mut tested, &mut jit) {
            panic!("frame {frame}: {e}");
        }
    }
    let mut stats = None;
    for config in [LINKED, JitConfig::default()] {
        let (mut a, mut b) = (console(), console());
        let mut jit = Jit::new(config).unwrap();
        for frame in 0..frames {
            a.run_frame();
            jit.run_frame(&mut b);
            assert!(same_state(&a, &b), "{config:?}, frame {frame}");
        }
        assert!(same_state(&a, &reference));
        stats = Some(jit.stats());
    }
    (reference.cpu.regs.d[7], stats.unwrap())
}

#[test]
fn polling_loops_are_skipped_up_to_the_interrupt() {
    if !Jit::supported() {
        return;
    }
    // move.b ($9000).w,d0; andi.b #1,d0; beq.s out; bra.s to the first; out: tst.b ($9000).w; beq.s
    // to the first: with a branch inside, and one that the wait takes.
    let two = [0x1038, 0x9000, 0x0200, 0x0001, 0x6702, 0x4E71, 0x4A38, 0x9000, 0x67EE];
    // The Z80 off, busy in its RAM, and reading ROM: ld a,($8000); jr to it.
    for sub in [&[][..], &[0x18, 0xFE], &[0x3A, 0x00, 0x80, 0x18, 0xFB]] {
        for wait in [&WAIT[..], &two] {
            let (waited, stats) = runs_alike(|| waiting(wait, sub), 8);
            assert!((6..=8).contains(&waited), "{waited} waits in 8 frames");
            assert!(stats.skipped > 8 * 5000, "{stats:?}");
            assert!(stats.dispatches + stats.interpreted < stats.skipped / 20, "{stats:?}");
        }
    }
}

#[test]
fn what_runs_once_a_frame_is_compiled_over_several() {
    if !Jit::supported() {
        return;
    }
    // A hundred blocks after the wait for the interrupt: bra.s past the next six words.
    let wait = [&WAIT[..], &[0x600C, 0, 0, 0, 0, 0, 0].repeat(100)].concat();
    let (waited, stats) = runs_alike(|| waiting(&wait, &[]), 24);
    assert!((22..=24).contains(&waited), "{waited} waits in 24 frames");
    assert!(stats.blocks_compiled > 100, "{stats:?}");
    let mut console = waiting(&wait, &[]);
    let mut jit = Jit::new(JitConfig::default()).unwrap();
    for frame in 0..24 {
        let before = jit.stats();
        jit.run_frame(&mut console);
        let blocks = (jit.stats() - before).blocks_compiled;
        assert!(blocks <= 20, "{blocks} blocks compiled in frame {frame}");
    }
}

#[test]
fn accesses_that_begin_at_a_device_do_not_fault() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let reads = [
        0x4BF9, 0x00C0, 0x0004, // lea     ($C00004).l,a5
        0x7E00,                 // moveq   #0,d7
        0x3015,                 // move.w  (a5),d0: the loop, a block of its own
        0x45F9, 0x00FF, 0x0000, // lea     ($FF0000).l,a2
        0x95FC, 0x003E, 0xFFFC, // suba.l  #$3EFFFC,a2
        0x3812,                 // move.w  (a2),d4
        0x284D,                 // movea.l a5,a4
        0x322C, 0x0004,         // move.w  $4(a4),d1
        0x47ED, 0x0006,         // lea     $6(a5),a3
        0x3423,                 // move.w  -(a3),d2
        0x584B,                 // addq.w  #4,a3
        0x361B,                 // move.w  (a3)+,d3
        0x5247,                 // addq.w  #1,d7
        0x0C47, 0x0400,         // cmpi.w  #$400,d7
        0x66D8,                 // bne.s   to the loop
        // The same code goes on with RAM there.
        0x4BF8, 0x9000,         // lea     ($9000).w,a5
        0x60D2,                 // bra.s   to the loop
    ];
    let (_, stats) = runs_alike_unskipped(|| program(&reads), 3);
    assert!(stats.devices > 500 && stats.fastmem_faults == 0, "{stats:?}");
}

/// A console whose program waits for the VDP again and again with `wait`, which reads its status:
/// `before` runs each time before it. The display is on, with 8 sprites that lie on each other; the
/// vertical interrupt's routine only reads the status, too, which clears its flags.
///
/// The program: lea ($C00004).l,a5; lea ($C00000).l,a6; the registers' values; the sprites;
/// move.w #$2000,sr; then forever `before`; `wait`; addq.w #1,d7; the sum of what is in d0.
fn waiting_for_vdp(before: &[u16], wait: &[u16], sub: &[u8]) -> MegaDrive {
    let mut words = vec![0x4BF9, 0x00C0, 0x0004, 0x4DF9, 0x00C0, 0x0000];
    // Display, interrupt and DMA on, sprites at $1000, 40 cells, steps of 1; the sprites' table is
    // written in steps of 2.
    for register in [0x8004, 0x8174, 0x8508, 0x8C81, 0x8F02] {
        words.extend([0x3ABC, register]);
    }
    words.extend([0x2ABC, 0x5000, 0x0000]);
    for sprite in 0..8 {
        for word in [128 + 100, 0x0500 | ((sprite + 1) % 8), 0x0001, 128 + 50] {
            words.extend([0x3CBC, word]);
        }
    }
    words.extend([0x3ABC, 0x8F01, 0x46FC, 0x2000]);
    let again = words.len();
    words.extend(before);
    words.extend(wait);
    words.extend([0x5247, 0xDC40]);
    let back = 2 * (again as i16 - words.len() as i16 - 1);
    words.extend([0x6000, back as u16]);
    let mut console = program(&words);
    let rom = console.bus.arena.region_mut(Memory::Rom);
    put(rom, 0x78, &[0, RESTART as u16]);
    // move.w (a5),d5; rte
    put(rom, RESTART, &[0x3A15, 0x4E73]);
    // The sprites' tiles are solid.
    console.bus.vdp.vram[32..160].fill(0x11);
    console.bus.sub.ram_mut()[..sub.len()].copy_from_slice(sub);
    console.bus.sub.reset = sub.is_empty();
    console
}

/// A fill of VRAM: `length` bytes at $8000.
fn fill(length: u16) -> Vec<u16> {
    let [high, low] = length.to_be_bytes().map(u16::from);
    // move.l #...,(a5) twice; move.w #$9780,(a5); move.l #$40000082,(a5); move.w #$1200,(a6)
    let registers = [0x2ABC, 0x9300 | low, 0x9400 | high, 0x3ABC, 0x9780];
    [&registers[..], &[0x2ABC, 0x4000, 0x0082, 0x3CBC, 0x1200]].concat()
}

/// Loops that wait for the status, with how many instructions of them are skipped in a frame at
/// least.
type Waits<'a> = &'a [(&'a str, &'a [u16], u64)];

const WAITS_FOR_DMA: Waits<'_> = &[
    ("move.w (a5),d0; btst #1,d0; bne.s", &[0x3015, 0x0800, 0x0001, 0x66F8], 8000),
    ("move.w ($C00004).l,d0; andi.w #2,d0; bne.s", &[0x3039, 0x00C0, 0x0004, 0x0240, 0x0002, 0x66F4], 6000),
    ("btst #1,(1,a5); bne.s", &[0x082D, 0x0001, 0x0001, 0x66F8], 5000),
    // move.w (a5),d0; btst #3,d0; beq.s over; nop; over: andi.w #2,d0; bne.s to the first
    ("a branch inside", &[0x3015, 0x0800, 0x0003, 0x6702, 0x4E71, 0x0240, 0x0002, 0x66F0], 1000),
];

const WAITS_FOR_THE_PICTURE: Waits<'_> = &[
    // The vertical blanking comes, or goes.
    ("move.w (a5),d0; andi.w #8,d0; beq.s", &[0x3015, 0x0240, 0x0008, 0x67F8], 8000),
    ("move.b (1,a5),d0; btst #3,d0; bne.s", &[0x102D, 0x0001, 0x0800, 0x0003, 0x66F6], 1000),
    // move.w (a5),d0; btst #2,d0; beq.s; move.w (a5),d0; btst #2,d0; bne.s
    ("for the horizontal one", &[0x3015, 0x0800, 0x0002, 0x67F8, 0x3015, 0x0800, 0x0002, 0x66F8], 3000),
];

#[test]
fn loops_that_poll_the_status_of_the_vdp_are_skipped() {
    if !Jit::supported() {
        return;
    }
    // Fills that end anywhere in a line, on lines with the picture and without, of which the short
    // ones leave little to skip.
    let programs =
        [(fill(3001), WAITS_FOR_DMA, true), (fill(37), WAITS_FOR_DMA, false), (vec![], WAITS_FOR_THE_PICTURE, true)];
    // The Z80 off, and reading ROM: ld a,($8000); jr to it.
    for sub in [&[][..], &[0x3A, 0x00, 0x80, 0x18, 0xFB]] {
        for (before, waits, long) in &programs {
            for &(what, wait, least) in *waits {
                let (waited, stats) = runs_alike_unskipped(|| waiting_for_vdp(before, wait, sub), 6);
                assert!(waited > 3, "{what}: {waited} waits");
                // The Z80 at the bus brings an event about every two iterations.
                if *long {
                    assert!(stats.skipped > 6 * least, "{what}: {stats:?}");
                }
            }
        }
    }
}

/// A console that waits for the VDP's status in a loop again and again: for any bit of it, with fills and
/// copies of VRAM, and interrupts that stop the loop anywhere, whose routine leaves its flags in RAM. The
/// Z80 does nothing, or keeps the bus busy, and reads the status, which clears flags of it, or writes to
/// the VDP meanwhile.
fn polling(rng: &mut Rng) -> MegaDrive {
    let mut before = Vec::new();
    // The display, the width, the horizontal interrupt and the step, each time.
    let registers = [
        rng.pick(&[0x8174, 0x8174, 0x8134]),
        rng.pick(&[0x8C81, 0x8C00]),
        rng.pick(&[0x8004, 0x8014]),
        0x8A00 | rng.below(40) as u16,
        0x8F01,
    ];
    for register in registers {
        before.extend([0x3ABC, register]);
    }
    let length = [1 + rng.below(100), 1 + rng.below(3000), rng.below(0x1_0000)][rng.below(3) as usize] as u16;
    match rng.below(4) {
        0 => {}
        1 => {
            // A copy to $8000: move.l #...,(a5); move.w #$97C0,(a5); move.l #$000000C2,(a5)
            let [high, low] = length.to_be_bytes().map(u16::from);
            before.extend([0x2ABC, 0x9300 | low, 0x9400 | high, 0x3ABC, 0x97C0, 0x2ABC, 0, 0x00C2]);
        }
        _ => before.extend(fill(length)),
    }
    // move #...,ccr
    before.extend([0x44FC, rng.next() as u16 & 0x1F]);
    let bit = rng.pick(&[1, 1, 1, 2, 3, 3, 5, 6, 7, 8, 9]);
    let low = bit & 7;
    let mut wait = match rng.below(6) {
        // move.w (a5),d0; btst #...,d0
        0 => vec![0x3015, 0x0800, bit],
        // move.w (a5),d0; andi.w #...,d0
        1 => vec![0x3015, 0x0240, 1 << bit | rng.pick(&[0, 1 << 3])],
        // btst #...,(1,a5), or of the upper byte: btst #...,(a5)
        2 if bit < 8 => vec![0x082D, low, 1],
        2 => vec![0x0815, low],
        // tst.b (1,a5), with bpl or bmi
        3 => vec![0x4A2D, 1],
        // move.w (a5),d0; btst #...,d0; beq.s over; nop; over: andi.w #...,d0
        4 => vec![0x3015, 0x0800, rng.below(10) as u16, 0x6702, 0x4E71, 0x0240, 1 << bit],
        // cmpi.w #...,(a5): all bits
        _ => vec![0x0C55, rng.next() as u16 & 0x3FF],
    };
    let branch = if wait[0] == 0x4A2D { [0x6A00, 0x6B00] } else { [0x6600, 0x6700] };
    wait.push(rng.pick(&branch) | (-2 * (wait.len() as i16 + 1)) as u16 & 0xFF);

    // The window shows $C00000, or ROM: ld hl,$6000; xor a; 7 times ld (hl),a; inc a; ld (hl),a twice.
    let mut sub = Vec::new();
    if rng.below(2) == 0 {
        sub = [&[0x21, 0x00, 0x60, 0xAF][..], &[0x77; 7], &[0x3C, 0x77, 0x77]].concat();
    }
    // ld hl,$1000, then the loop.
    sub.extend([0x21, 0x00, 0x10]);
    let again = sub.len();
    for _ in 0..1 + rng.below(8) {
        let value = rng.pick(&[0x40, 0x80, 0x81, 0x8A, 0x8C, 0x8F, 0x93, 0x94, 0x97]);
        sub.extend(match rng.below(10) {
            // ld a,($7F05), or ($8005) in the window; add a,(hl); ld (hl),a
            0 | 1 => vec![0x3A, 0x05, 0x7F, 0x86, 0x77],
            2 => vec![0x3A, 0x05, 0x80, 0x86, 0x77],
            // ld a,...; ld ($7F04),a, or in the window
            3 => vec![0x3E, value, 0x32, 0x04, 0x7F],
            4 => vec![0x3E, value, 0x32, 0x04, 0x80],
            // The same with ($7F00): the Z80 may write more than the chip takes.
            5 => vec![0x3E, value, 0x32, 0x00, rng.pick(&[0x7F, 0x80])],
            // ld b,...; djnz to itself
            6 => vec![0x06, rng.next() as u8, 0x10, 0xFE],
            // ld a,($8000) three times
            _ => [0x3A, 0x00, 0x80].repeat(3),
        });
    }
    sub.extend([0x18, (again as i64 - sub.len() as i64 - 2) as u8]);
    let mut console = waiting_for_vdp(&before, &wait, if rng.below(5) == 0 { &[] } else { &sub });
    put(console.bus.arena.region_mut(Memory::Rom), 0x70, &[0, RESTART as u16]);
    console
}

#[test]
fn waits_for_the_status_run_alike() {
    if !Jit::supported() {
        return;
    }
    let (mut most, mut rounds) = (0, 0);
    for seed in 1..=120 {
        let (waited, stats) = runs_alike_unskipped(|| polling(&mut Rng(seed * 0x9E37_79B9)), 3);
        most += u32::from(stats.skipped > 10 * (stats.interpreted + stats.dispatches));
        rounds += u32::from(waited > 3);
    }
    assert!(most > 15 && rounds > 50, "{most} mostly skipped, {rounds} waited more than once a frame");
}

#[test]
fn a_watch_on_the_status_sees_each_read_of_a_polling_loop() {
    if !Jit::supported() {
        return;
    }
    let console = || {
        let mut watch = okmd_core::watch::BusWatch::default();
        watch.add(0xC0_0004, 0xC0_0005, true, false);
        let mut console = waiting_for_vdp(&fill(3001), WAITS_FOR_DMA[0].1, &[]);
        console.bus.set_watch(Some(watch)).unwrap();
        console
    };
    let (mut a, mut b) = (console(), console());
    let mut jit = Jit::new(JitConfig::default()).unwrap();
    for _ in 0..2 {
        a.run_frame();
        jit.run_frame(&mut b);
    }
    let hits = a.bus.take_watch_hits();
    assert!(hits.len() > 2 * 3000, "{} reads", hits.len());
    assert_eq!(hits, b.bus.take_watch_hits());
}

/// A console that fills VRAM, or another of the VDP's memories, in a loop again and again: anything
/// that a game may do so, with interrupts, and a Z80 that does nothing, or keeps the bus busy, or
/// writes to the VDP meanwhile.
fn filling(rng: &mut Rng) -> MegaDrive {
    let long = rng.below(2) == 0;
    let value = [0, rng.next() as u32][rng.below(2) as usize];
    let (constant, absolute) = (rng.below(3) == 0, rng.below(3) == 0);
    // move of d1 or of the value, to (a6) or to ($C00000).l
    let mut write = vec![if long { 0x2C81 } else { 0x3C81 }];
    if absolute {
        write[0] = write[0] & 0xF03F | 0x03C0;
    }
    if constant {
        write[0] = write[0] & 0xFFC0 | 0x3C;
        write.extend((long).then_some((value >> 16) as u16));
        write.push(value as u16);
    }
    if absolute {
        write.extend([0x00C0, 0]);
    }
    let mut lines = write.repeat(1 + rng.below(9) as usize);
    // dbra d2 to the first
    lines.extend([0x51CA, (-2 * (lines.len() as i16 + 1)) as u16]);
    let count = [rng.below(8), rng.below(200), rng.below(1200)][rng.below(3) as usize] as u16;
    let code = rng.pick(&[1, 1, 1, 1, 1, 3, 5]);
    let address = rng.next() as u16 & if rng.below(8) == 0 { !0 } else { !1 };
    let mut before = Vec::new();
    // The display, the width, the step and the horizontal interrupt, each time.
    let registers = [
        rng.pick(&[0x8174, 0x8134, 0x8134]),
        rng.pick(&[0x8C81, 0x8C00]),
        rng.pick(&[0x8F02, 0x8F02, 0x8F02, 0x8F02, 0x8F01, 0x8F80]),
        rng.pick(&[0x8004, 0x8004, 0x8014]),
        0x8A00 | rng.below(40) as u16,
    ];
    for register in registers {
        before.extend([0x3ABC, register]);
    }
    // move.l #...,(a5); move.l #...,d1; move.l #...,d2, of which the lower half counts; move #...,ccr
    before.extend([0x2ABC, code << 14 | address & 0x3FFF, code << 2 & 0xF0 | address >> 14]);
    before.extend([0x223C, (value >> 16) as u16, value as u16, 0x243C, rng.next() as u16, count]);
    before.extend([0x44FC, rng.next() as u16 & 0x1F]);
    // Reading ROM all the time; and: ld hl,$6000; xor a; 7 times ld (hl),a; inc a; ld (hl),a twice, for
    // the window to show $C00000; then ld ($8000),a; djnz to itself; jr to the ld.
    let window = [&[0x21, 0x00, 0x60, 0xAF][..], &[0x77; 7], &[0x3C, 0x77, 0x77]].concat();
    let writes = [&window[..], &[0x32, 0x00, 0x80, 0x10, 0xFE, 0x18, 0xF9]].concat();
    // Those that reach the VDP between the events that an often used window brings, before the chip has
    // got what the loop wrote. The upper half of the status, which c sums up, tells of its FIFO, there:
    // ld a,($8004); add a,c; rlca; ld c,a; jr to the ld.
    let sum = [0x81, 0x07, 0x4F, 0x18];
    let reads = [&window[..], &[0x3A, 0x04, 0x80], &sum, &[0xF8]].concat();
    // Or at $7F04, or a write at $7F00, after some reads of ROM.
    let rom = [0x3A, 0x00, 0x80];
    let reads_near = [&rom.repeat(3)[..], &[0x3A, 0x04, 0x7F], &sum, &[0xEF]].concat();
    let writes_near = [&rom.repeat(8)[..], &[0x32, 0x00, 0x7F, 0x18, 0xE3]].concat();
    let subs = [&[][..], &[], &[0x3A, 0x00, 0x80, 0x18, 0xFB], &writes, &reads, &reads_near, &writes_near];
    let sub = rng.pick(&subs);
    let mut console = waiting_for_vdp(&before, &lines, sub);
    put(console.bus.arena.region_mut(Memory::Rom), 0x70, &[0, RESTART as u16]);
    console
}

#[test]
fn loops_that_fill_vram_run_alike() {
    if !Jit::supported() {
        return;
    }
    let mut most = 0;
    for seed in 1..=120 {
        let (_, stats) = runs_alike_unskipped(|| filling(&mut Rng(seed * 0x9E37_79B9)), 3);
        most += u32::from(stats.skipped > 10 * (stats.interpreted + stats.dispatches));
    }
    assert!(most > 60, "{most}");
}

#[test]
fn a_loop_that_filled_vram_may_write_elsewhere() {
    if !Jit::supported() {
        return;
    }
    // lea ($FF2000).l,a0; btst #0,d7; bne.s over; lea ($C00000).l,a0; over: move.w #300,d2
    let before = [0x41F9, 0x00FF, 0x2000, 0x0807, 0, 0x6606, 0x41F9, 0x00C0, 0, 0x343C, 300];
    // move.w d7,(a0); dbra d2 to it
    let (rounds, stats) = runs_alike(|| waiting_for_vdp(&before, &[0x3087, 0x51CA, 0xFFFC], &[]), 3);
    assert!(rounds > 20 && stats.interpreted > 10 * 300, "{rounds} rounds, {stats:?}");
}

#[test]
fn a_loop_that_fills_vram_changes_with_its_rom() {
    if !Jit::supported() {
        return;
    }
    // move.l d1,(a6) twice; dbra d2 to the first
    let lines = [0x2C81, 0x2C81, 0x51CA, 0xFFFA];
    let console = || waiting_for_vdp(&[0x343C, 300], &lines, &[]);
    let (mut a, mut b) = (console(), console());
    let code = lines.map(u16::to_be_bytes).concat();
    let at = a.bus.arena.region(Memory::Rom).windows(code.len()).position(|w| w == code).unwrap();
    let mut jit = Jit::new(JitConfig::default()).unwrap();
    // The second write becomes move.l d7,(a6), and what it was again.
    let patch = RomPatch { addr: at as u32 + 2, value: 0x2C87, mask: 0xFFFF, compare: None };
    for patches in [&[][..], &[patch], &[]] {
        [&mut a, &mut b].iter_mut().for_each(|console| console.bus.set_rom_patches(patches).unwrap());
        for _ in 0..2 {
            a.run_frame();
            jit.run_frame(&mut b);
        }
        assert!(same_state(&a, &b), "{patches:?}");
    }
    assert!(jit.stats().skipped > 1000, "{:?}", jit.stats());
}

#[test]
fn a_watch_on_the_data_port_sees_each_write_of_a_loop_that_fills_vram() {
    if !Jit::supported() {
        return;
    }
    let console = || {
        let mut watch = okmd_core::watch::BusWatch::default();
        watch.add(0xC0_0000, 0xC0_0003, true, true);
        // move.w #300,d2; then move.l d1,(a6); dbra d2 to it
        let mut console = waiting_for_vdp(&[0x343C, 300], &[0x2C81, 0x51CA, 0xFFFC], &[]);
        console.bus.set_watch(Some(watch)).unwrap();
        console
    };
    let (mut a, mut b) = (console(), console());
    let mut jit = Jit::new(JitConfig::default()).unwrap();
    for _ in 0..2 {
        a.run_frame();
        jit.run_frame(&mut b);
    }
    assert!(same_state(&a, &b));
    let hits = a.bus.take_watch_hits();
    assert!(hits.len() > 2 * 3000, "{} writes", hits.len());
    assert_eq!(hits, b.bus.take_watch_hits());
}

#[test]
fn a_loop_that_polls_the_flags_of_the_sprites_sees_them() {
    if !Jit::supported() {
        return;
    }
    // move.w (a5),d0; btst #5,d0; beq.s to it
    let (waited, _) = runs_alike_unskipped(|| waiting_for_vdp(&[], &[0x3015, 0x0800, 0x0005, 0x67F8], &[]), 4);
    assert!(waited > 3 * 16, "{waited}: one on each line of the sprites");
}

#[test]
fn a_difference_on_the_z80_s_side_is_found() {
    if !Jit::supported() {
        return;
    }
    // inc hl; jr to it, for which come dec hl and another byte behind the code.
    let console = |code: &[u8]| waiting(&WAIT, code);
    for (other, found) in [(&[0x2B, 0x18, 0xFD, 0][..], "the Z80: "), (&[0x23, 0x18, 0xFD, 7], "$A00003: $00 vs $07")] {
        let (mut reference, mut tested) = (console(&[0x23, 0x18, 0xFD, 0]), console(other));
        let mut jit = Jit::new(UNLINKED).unwrap();
        let e = lockstep::run_frame_compared(&mut reference, &mut tested, &mut jit).unwrap_err();
        assert!(e.contains(found), "{e}");
    }
}

#[test]
fn a_polling_loop_sees_what_the_z80_writes() {
    if !Jit::supported() {
        return;
    }
    // The window shows $FF8000 after 9 writes of 1 to $6000. Then the Z80 changes $FF9000 again
    // and again: ld hl,$6000; ld a,1; 9 times ld (hl),a; ld a,1; ld ($9000),a; djnz to itself, twice;
    // jr to the second ld a.
    let mut sub = vec![0x21, 0x00, 0x60, 0x3E, 0x01];
    sub.extend([0x77; 9]);
    sub.extend([0x3E, 0x01, 0x32, 0x00, 0x90, 0x10, 0xFE, 0x10, 0xFE, 0x18, 0xF5]);
    let (waited, stats) = runs_alike(|| waiting(&WAIT, &sub), 4);
    assert!(waited > 30, "{waited} waits in 4 frames");
    assert!(stats.skipped > 4 * 2000, "{stats:?}");
}

/// What was compiled for one console is not run on another once it is dropped.
#[test]
fn a_jit_runs_two_consoles_in_turns() {
    if !Jit::supported() {
        return;
    }
    // inc hl or dec hl; jr to it, and addq.w or subq.w #1,d7 in the 68000's loop.
    let console = |sub: u8, step: u16| {
        let mut console = program(&[step, 0x60FC]);
        console.bus.sub.ram_mut()[..3].copy_from_slice(&[sub, 0x18, 0xFD]);
        console.bus.sub.reset = false;
        console
    };
    let consoles = || [console(0x23, 0x5247), console(0x2B, 0x5347)];
    let (mut a, mut b) = (consoles(), consoles());
    let mut jit = Jit::new(LINKED).unwrap();
    for turn in 0..4 {
        for (a, b) in a.iter_mut().zip(&mut b) {
            a.run_frame();
            jit.flush();
            jit.run_frame(b);
            assert!(same_state(a, b), "turn {turn}");
        }
    }
}

/// The Z80 waits for the bus while the VDP has it for longer than ten frames.
#[test]
fn the_z80_waits_for_a_long_dma() {
    if !Jit::supported() {
        return;
    }
    #[rustfmt::skip]
    let dma = [
        0x4BF9, 0x00C0, 0x0004, // lea    ($C00004).l,a5
        0x2ABC, 0x8F02, 0x8174, // move.l #$8F028174,(a5): steps of 2, the display and DMA on
        0x2ABC, 0x9300, 0x9400, // move.l #$93009400,(a5): 65536 words
        0x2ABC, 0x9500, 0x9600, // move.l #$95009600,(a5): from ROM
        0x3ABC, 0x9700,         // move.w #$9700,(a5)
        0x2ABC, 0x4000, 0x0080, // move.l #$40000080,(a5): to VRAM
        0x5247,                 // addq.w #1,d7
        0x60F6,                 // bra.s  to the last move
    ];
    let console = || {
        let mut console = program(&dma);
        // ld a,($8000); inc hl; jr to it
        console.bus.sub.ram_mut()[..6].copy_from_slice(&[0x3A, 0x00, 0x80, 0x23, 0x18, 0xFA]);
        console.bus.sub.reset = false;
        console
    };
    // Each of them goes on to the end of a DMA.
    let (done, stats) = runs_alike_unskipped(console, 12);
    assert!(done > 10, "{done} in 12 frames");
    assert!(stats.z80.accesses > 10, "{stats:?}");
}

/// Puts the registers' addresses that [`REACH`] works with, and a register's value, before `words`:
/// lea ($C00000).l,a6; lea ($C00004).l,a5; lea ($A11100).l,a4; lea ($A00000).l,a3;
/// lea ($A10003).l,a2; move.w #$8174,(a5): the display and DMA on.
fn with_devices(words: &[u16]) -> Vec<u16> {
    #[rustfmt::skip]
    let addresses = [
        0x4DF9, 0x00C0, 0x0000, 0x4BF9, 0x00C0, 0x0004, 0x49F9, 0x00A1, 0x1100, 0x47F9, 0x00A0, 0x0000,
        0x45F9, 0x00A1, 0x0003, 0x3ABC, 0x8174,
    ];
    [&addresses[..], words].concat()
}

/// A loop that reaches every device in all ways that compiled code does.
#[rustfmt::skip]
const REACH: [u16; 68] = [
    0x3ABC, 0x8F02,                 // move.w  #$8F02,(a5): steps of 2
    0x2ABC, 0x4000, 0x0000,         // move.l  #$40000000,(a5): writes at 0
    0x7C0F,                         // moveq   #15,d6
    0x3C87,                         // fill: move.w d7,(a6), an entry of its own
    0x2C81,                         // move.l  d1,(a6)
    0x3CC0,                         // move.w  d0,(a6)+
    0x3D02,                         // move.w  d2,-(a6)
    0x1C83,                         // move.b  d3,(a6)
    0x51CE, 0xFFF4,                 // dbra    d6,fill
    0x2ABC, 0x0000, 0x0000,         // move.l  #0,(a5): reads at 0
    0x2016,                         // move.l  (a6),d0
    0xD256,                         // add.w   (a6),d1
    0xB656,                         // cmp.w   (a6),d3
    0x54C4,                         // scc     d4
    0xC5D6,                         // muls.w  (a6),d2
    0x44D6,                         // move.w  (a6),ccr
    0xD784,                         // addx.l  d4,d3
    0x3056,                         // movea.w (a6),a0
    0xD0D6,                         // adda.w  (a6),a0
    0x3216,                         // move.w  (a6),d1
    0x0C55, 0x3400,                 // cmpi.w  #$3400,(a5)
    0x5AC4,                         // spl     d4
    0x3039, 0x00C0, 0x0008,         // move.w  ($C00008).l,d0: the counters
    0xD441,                         // add.w   d1,d2
    0x33FC, 0x0100, 0x00A1, 0x1100, // move.w  #$100,($A11100).l
    0x33FC, 0x0100, 0x00A1, 0x1200, // move.w  #$100,($A11200).l
    0x0814, 0x0000,                 // btst    #0,(a4)
    0x56C5,                         // sne     d5
    0x1687,                         // move.b  d7,(a3)
    0x1743, 0x0001,                 // move.b  d3,1(a3)
    0x142B, 0x0004,                 // move.b  4(a3),d2
    0x38BC, 0x0000,                 // move.w  #0,(a4)
    0x4A12,                         // tst.b   (a2)
    0x6602,                         // bne.s   over the next
    0x5281,                         // addq.l  #1,d1
    0x2ABC, 0x9320, 0x9400,         // move.l  #$93209400,(a5): DMA of 32 words
    0x2ABC, 0x9500, 0x9610,         // move.l  #$95009610,(a5): from $2000
    0x3ABC, 0x9700,                 // move.w  #$9700,(a5)
    0x2ABC, 0x4000, 0x0080,         // move.l  #$40000080,(a5): to 0
    0x5247,                         // addq.w  #1,d7
    0x6000, 0xFF7A,                 // bra.w   to the start
];

#[test]
fn devices_are_reached_from_compiled_code() {
    if !Jit::supported() {
        return;
    }
    // The Z80 off, counting in its RAM, which is ld hl,4; inc (hl); jr to that, and reading ROM:
    // ld a,($8000); jr to it.
    for sub in [&[][..], &[0x21, 0x04, 0x00, 0x34, 0x18, 0xFD], &[0x3A, 0x00, 0x80, 0x18, 0xFB]] {
        let console = || {
            let mut console = program(&with_devices(&REACH));
            console.bus.sub.ram_mut()[..sub.len()].copy_from_slice(sub);
            console.bus.sub.reset = sub.is_empty();
            console
        };
        let (count, stats) = runs_alike_unskipped(console, 6);
        assert!(count > 100, "{count} iterations");
        // An iteration has 106 of them, and the interpreter little but what comes shortly before an event.
        assert!(stats.devices > u64::from(count) * 95, "{count} iterations, {stats:?}");
        assert!(stats.interpreted < stats.devices / 10 && stats.fastmem_faults == 0, "{stats:?}");
    }
}

#[test]
fn an_address_that_was_a_device_s_may_be_anything() {
    if !Jit::supported() {
        return;
    }
    // A table of addresses at $1000, 0 at its end: the data port, RAM, the Z80's bus, ROM, RAM with an
    // upper byte, the data port again, whose next word is the control port, the counters, nothing, the
    // controllers, the Z80's RAM, an odd one in the VDP and in RAM, and the RAM's last word. Each is
    // where the code was compiled for first, for another table.
    const ADDRESSES: [u32; 13] = [
        0xC0_0000,
        0xFF_1000,
        0xA1_1100,
        0x00_1800,
        0x12FF_2000,
        0xC0_0002,
        0xC0_0008,
        0x80_0000,
        0xA1_0002,
        0xA0_0010,
        0xC0_0001,
        0xFF_1001,
        0xFFFF_FFFE,
    ];
    #[rustfmt::skip]
    let words = [
        0x41F8, 0x1000,         // lea     ($1000).w,a0
        0x2258,                 // again: movea.l (a0)+,a1
        0x2009,                 // move.l  a1,d0
        0x67F6,                 // beq.s   to the lea
        0x6104,                 // bsr.s   reach
        0x5247,                 // addq.w  #1,d7
        0x60F4,                 // bra.s   to again
        0x3287,                 // reach: move.w d7,(a1)
        0x3411,                 // move.w  (a1),d2
        0xD682,                 // add.l   d2,d3
        0x1287,                 // move.b  d7,(a1)
        0x1411,                 // move.b  (a1),d2
        0xD682,                 // add.l   d2,d3
        0x2283,                 // move.l  d3,(a1)
        0x2411,                 // move.l  (a1),d2
        0xD682,                 // add.l   d2,d3
        0x4E75,                 // rts
    ];
    let mut devices = 0;
    for first in 0..ADDRESSES.len() {
        let console = || {
            let mut console = program(&words);
            let rom = console.bus.arena.region_mut(Memory::Rom);
            for i in 0..ADDRESSES.len() {
                let addr = ADDRESSES[(first + i) % ADDRESSES.len()];
                put(rom, 0x1000 + 4 * i, &[(addr >> 16) as u16, addr as u16]);
            }
            // An address error goes on with the next address: lea ($EFFC).w,a7; addq.l #1,d6;
            // jmp to the addq.w.
            put(rom, 0xC, &[0, RESTART as u16]);
            put(rom, RESTART, &[0x4FF8, 0xF000, 0x5286, 0x4EF8, CODE as u16 + 12]);
            console
        };
        let (count, stats) = runs_alike_unskipped(console, 3);
        assert!(count > 1000, "from {:06X}: {count}", ADDRESSES[first]);
        devices += stats.devices;
    }
    assert!(devices > 10_000, "{devices}");
}

#[test]
fn a_write_to_the_cartridge_s_registers_maps_other_memory_for_the_next_instruction() {
    if !Jit::supported() {
        return;
    }
    // Forever: move.b d7,($A130F3).l, which chooses the bank at $80000; move.w ($80000).l,d0;
    // add.l d0,d1; jsr ($80200).l; addq.w #1,d7; andi.w #3,d7; addq.l #1,d6; bra.s to the first.
    #[rustfmt::skip]
    let words = [
        0x13C7, 0x00A1, 0x30F3, 0x3039, 0x0008, 0x0000, 0xD280, 0x4EB9, 0x0008, 0x0200, 0x5247, 0x0247, 3, 0x5286,
        0x60E2,
    ];
    let console = || {
        let mut rom = vec![0; 0x20_0000];
        put(&mut rom, 0, &[0xFFFF, 0xF000, 0, CODE as u16]);
        rom[0x100..0x110].copy_from_slice(b"SEGA SSF        ");
        put(&mut rom, CODE, &words);
        for bank in 0..4 {
            // A routine that adds a number of its own, and a number: addq.l #n,d5; rts.
            put(&mut rom, 0x8_0000 * bank + 0x200, &[0x5085 | (bank as u16) << 9, 0x4E75]);
            if bank != 0 {
                put(&mut rom, 0x8_0000 * bank, &[bank as u16 * 0x111]);
            }
        }
        let cart = Cartridge::parse(&rom).unwrap();
        assert!(cart.banked);
        MegaDrive::new(&cart, Some(Region::Americas), [Pad::ThreeButtons; 2]).unwrap()
    };
    let (mut a, mut b) = (console(), console());
    let mut jit = Jit::new(LINKED).unwrap();
    for frame in 0..3 {
        a.run_frame();
        jit.run_frame(&mut b);
        assert!(same_state(&a, &b), "frame {frame}: {:X?}\n{:X?}", a.cpu.regs, b.cpu.regs);
    }
    assert!(a.cpu.regs.d[6] > 2000 && a.cpu.regs.d[5] > 2000, "{:X?}", a.cpu.regs);
}

/// `console` with its Z80 writing one of `values` to $FF9000 and then the other, over and over.
fn with_the_z80_writing(mut console: MegaDrive, delay: u8, values: [u8; 2]) -> MegaDrive {
    let mut sub = vec![0x21, 0x00, 0x60, 0x3E, 0x01];
    // The window shows $FF8000 after 9 writes of 1 to $6000. Then, over and over: ld b,`delay`;
    // ld a,; ld ($9000),a; djnz to itself; ld b,5; ld a,; ld ($9000),a; djnz to itself.
    sub.extend([0x77; 9]);
    sub.extend([0x06, delay, 0x3E, values[0], 0x32, 0x00, 0x90, 0x10, 0xFE]);
    sub.extend([0x06, 5, 0x3E, values[1], 0x32, 0x00, 0x90, 0x10, 0xFE, 0x18, 0xEC]);
    console.bus.sub.ram_mut()[..sub.len()].copy_from_slice(&sub);
    console.bus.sub.reset = false;
    console
}

#[test]
fn a_displacement_in_ram_that_the_z80_changes_is_that_fetched() {
    if !Jit::supported() {
        return;
    }
    // At $FF8FF6, a loop: 4 instructions of 4 cycles; add.w (,a1),d7, whose displacement at $FF9000 is
    // $0 or $100; addq.w #1,d3; bra.s to the start.
    let words = [0x5243, 0x5242, 0x5242, 0x4E71, 0xDE69, 0, 0x5243, 0x60F0];
    for delay in 1..16 {
        let console = || {
            // lea ($FF3000).l,a1; jmp to the loop
            let mut console = program(&[0x43F9, 0x00FF, 0x3000, 0x4EF9, 0x00FF, 0x8FF6]);
            let ram = console.bus.arena.region_mut(Memory::Ram);
            put(ram, 0x8FF6, &words);
            put(ram, 0x3000, &[1]);
            put(ram, 0x3100, &[2]);
            with_the_z80_writing(console, delay, [0, 1])
        };
        let (sum, stats) = runs_alike_unskipped(console, 1);
        assert!(sum > 1000 && stats.self_modified < 3, "{delay}: {sum}, {stats:?}");
    }
}

#[test]
fn code_in_ram_that_the_z80_changes_runs_as_fetched() {
    if !Jit::supported() {
        return;
    }
    // At $FF8FF6: `first`; addq.w #1,d2; addq.w #1,d2; nop; `first` once more; and at $FF9000, whose
    // byte the Z80 writes, moveq #1,d0 or moveq #1,d1; add.l d0,d7; add.l d1,d6; moveq #0,d0;
    // moveq #0,d1; bra.s to `start`.
    let words = |start: u16, first| {
        let back = 0x6000 | start.wrapping_sub(0x900C) & 0xFF;
        [first, 0x5242, 0x5242, 0x4E71, first, 0x7001, 0xDE80, 0xDC81, 0x7000, 0x7200, back]
    };
    let console = |start, first, delay| {
        // lea ($A11100).l,a4; jmp to `start`
        let mut console = program(&[0x49F9, 0x00A1, 0x1100, 0x4EF9, 0x00FF, start]);
        put(console.bus.arena.region_mut(Memory::Ram), 0x8FF6, &words(start, first));
        with_the_z80_writing(console, delay, [0x70, 0x72])
    };
    // move.w (a4),d3 brings the Z80 up to it, and addq.w #1,d3 leaves that to the next event, which
    // may come before the first instruction of a block: the one that changes.
    for (start, first) in [(0x8FF6, 0x3614), (0x8FF6, 0x5243), (0x9000, 0x5243)] {
        // Code that changes is soon left to the interpreter: each delay is another chance.
        for delay in 1..16 {
            let (sum, _) = runs_alike_unskipped(|| console(start, first, delay), 1);
            assert!(sum > 100, "{start:04X}, {first:04X}, {delay}: {sum}");
        }
    }
}

#[test]
fn code_in_ram_that_changes_what_comes_after_it_runs_as_fetched() {
    if !Jit::supported() {
        return;
    }
    // At $FF2000, a loop: move.w d1,(a0); 5 of addq.w #1,d7, one of which that makes addq.w #2,d7 and
    // back; eor.w d2,d1; bra.s to the start
    let words = [0x3081, 0x5247, 0x5247, 0x5247, 0x5247, 0x5247, 0xB541, 0x60F0];
    for changed in 1..=5 {
        let console = || {
            // lea to that one,a0; move.w #$5447,d1; move.w #$5247^$5447,d2; jmp to the loop
            let at = 0x2000 + 2 * changed;
            let start = [0x41F9, 0x00FF, at, 0x323C, 0x5447, 0x343C, 0x5247 ^ 0x5447, 0x4EF9, 0x00FF, 0x2000];
            let mut console = program(&start);
            put(console.bus.arena.region_mut(Memory::Ram), 0x2000, &words);
            console
        };
        let (sum, stats) = runs_alike_unskipped(console, 1);
        assert!(sum > 1000 && stats.self_modified > 0, "{changed}: {sum}, {stats:?}");
    }
}

/// A console that runs instructions with displacements at $FF2000, of `rng`'s, again and again. It
/// changes all of these each time before, and an ADDQ in their middle every 16 times. $FF1000 counts.
fn with_displacements_that_change(rng: &mut Rng) -> MegaDrive {
    let mut code: Vec<u16> = Vec::new();
    let mut quick = 0;
    for i in 0..10 {
        if i == 5 {
            quick = code.len() as u16;
            // Then MOVE.B from (An)+ or -(An) to a displacement from the same register.
            let r = rng.below(7) as u16;
            code.extend([0x5247, 0x1140 | r << 9 | rng.pick(&[0x18, 0x20]) | r, 0]);
        }
        let (op, words) = loop {
            let mut words = Vec::new();
            rng.instruction(&mut words);
            let op = decode(words[0]);
            let jumps = matches!(op, Op::Jmp { .. } | Op::Jsr { .. } | Op::MoveToSr { .. });
            if compiles(op) && !jumps && format!("{op:?}").contains("Disp(") {
                words.truncate(op.words(words[0]) as usize);
                break (op, words);
            }
        };
        assert_eq!(op.words(words[0]) as usize, words.len());
        code.extend(words);
    }
    code.push(0x4E75);
    let in_ram = |word: u16| [0x00FF, 0x2000 + 2 * word];
    let mut console = program(&[]);
    put(console.bus.arena.region_mut(Memory::Ram), 0x2000, &code);
    let mut words = Vec::new();
    let mut pc = 0xFF_2000;
    loop {
        let block = decode_block(&console.bus.arena, pc);
        for insn in &block.insns {
            for i in (0..insn.count).filter(|i| displacements(insn) >> i & 1 != 0) {
                // addi.w #,().l
                let [high, low] = in_ram(((insn.pc - 0xFF_2000) / 2 + i) as u16);
                words.extend([0x0679, (rng.next() as i16 >> rng.below(12)) as u16 & !1, high, low]);
            }
        }
        pc = match block.end {
            BlockEnd::Control => break,
            BlockEnd::Next(pc) => pc,
            // It reaches nothing at an address in it.
            BlockEnd::Interpret(pc) => {
                let opcode = code[(pc - 0xFF_2000) as usize / 2];
                pc + 2 * decode(opcode).words(opcode)
            }
        };
    }
    let [high, low] = in_ram(quick);
    // move.w ($FF1002).l,d0; lsl.w #5,d0; andi.w #$E00,d0; ori.w #$5047,d0; move.w d0,().l;
    // movem.l (TABLE).w,d0-a6; jsr $FF2000; addq.l #1,($FF1000).l; jmp to the start
    words.extend([0x3039, 0x00FF, 0x1002, 0xEB48, 0x0240, 0x0E00, 0x0040, 0x5047, 0x33C0, high, low]);
    words.extend([0x4CF8, 0x7FFF, TABLE as u16, 0x4EB9, 0x00FF, 0x2000, 0x52B9, 0x00FF, 0x1000]);
    words.extend([0x4EF8, CODE as u16]);
    let rom = console.bus.arena.region_mut(Memory::Rom);
    put(rom, CODE, &words);
    for r in 0..15 {
        let v = match r {
            0..8 => rng.value(),
            _ if rng.below(8) == 0 => rng.address(),
            _ => 0xFFFF_9000 + rng.below(0x2000) as u32 * 2,
        };
        put(rom, TABLE + 4 * r, &[(v >> 16) as u16, v as u16]);
    }
    for vector in 2..64 {
        put(rom, 4 * vector, &[0, RESTART as u16]);
    }
    // lea ($F000).w,a7; addq.l #1,($FF1000).l; jmp to the start
    put(rom, RESTART, &[0x4FF8, 0xF000, 0x52B9, 0x00FF, 0x1000, 0x4EF8, CODE as u16]);
    console
}

#[test]
fn displacements_in_ram_that_change_are_read_as_the_code_runs() {
    if !Jit::supported() {
        return;
    }
    let (mut runs, mut changes) = (0, 0);
    for seed in 1..=160_u64 {
        let console = || with_displacements_that_change(&mut Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1));
        let mut ran = console();
        ran.run_frame();
        runs += u64::from(ran.bus.peek16(0xFF_1002));
        changes += runs_alike_unskipped(console, 1).1.self_modified;
    }
    // Mostly the ADDQ is what changed.
    assert!(runs > 160 * 40 && changes < runs / 5, "{changes} changes found in {runs} runs");
}

#[test]
fn what_was_a_displacement_that_changes_is_compared_as_another_word() {
    if !Jit::supported() {
        return;
    }
    // Over and over, at $FF2000: add.w (`offset`,a1),d7; addq.w #1,d7; rts. Then the two the other way
    // round, so that the ADD is where the displacement was.
    let mut start = vec![0x43F9, 0x00FF, 0x3000];
    for words in [
        [0xDE69, 0, 0x5247, 0x4E75],
        [0xDE69, 2, 0x5247, 0x4E75],
        [0x5247, 0xDE69, 0, 0x4E75],
        [0x5247, 0x9E69, 2, 0x4E75],
    ] {
        // move.l #,($FF2000).l; move.l #,($FF2004).l; jsr $FF2000
        start.extend([0x23FC, words[0], words[1], 0x00FF, 0x2000, 0x23FC, words[2], words[3], 0x00FF, 0x2004]);
        start.extend([0x4EB9, 0x00FF, 0x2000]);
    }
    start.extend([0x4EF8, CODE as u16]);
    let console = || {
        let mut console = program(&start);
        put(console.bus.arena.region_mut(Memory::Ram), 0x3000, &[1, 0x100]);
        console
    };
    let (sum, stats) = runs_alike_unskipped(console, 1);
    assert!(sum > 1000 && stats.self_modified > 4, "{sum}, {stats:?}");
}

#[test]
fn code_in_ram_that_changes_displacements_after_it_runs_as_fetched() {
    if !Jit::supported() {
        return;
    }
    // At $FF2000, a loop: move.w d1,(a0); 5 of add.w (0,a1),d7, one of which that makes add.w (2,a1),d7
    // and back; eor.w d2,d1; bra.s to the start
    let mut words = vec![0x3081];
    words.extend([0xDE69, 0].repeat(5));
    words.extend([0xB541, 0x60E6]);
    for changed in 0..5 {
        let console = || {
            // lea to that displacement,a0; lea ($FF3000).l,a1; moveq #0,d1; moveq #2,d2; jmp to the loop
            let at = 0x2004 + 4 * changed;
            let start = [0x41F9, 0x00FF, at, 0x43F9, 0x00FF, 0x3000, 0x7200, 0x7402, 0x4EF9, 0x00FF, 0x2000];
            let mut console = program(&start);
            let ram = console.bus.arena.region_mut(Memory::Ram);
            put(ram, 0x2000, &words);
            put(ram, 0x3000, &[1, 0x100]);
            console
        };
        let (sum, stats) = runs_alike_unskipped(console, 1);
        assert!(sum > 1000 && stats.self_modified > 0, "{changed}: {sum}, {stats:?}");
    }
}

#[test]
fn a_watch_on_a_device_sees_each_access_of_compiled_code() {
    if !Jit::supported() {
        return;
    }
    let console = || {
        let mut watch = okmd_core::watch::BusWatch::default();
        watch.add(0xC0_0000, 0xC0_0001, true, true);
        watch.add(0xA0_0001, 0xA0_0001, false, true);
        let mut console = program(&with_devices(&REACH));
        console.bus.set_watch(Some(watch)).unwrap();
        console
    };
    let (mut a, mut b) = (console(), console());
    let mut jit = Jit::new(LINKED).unwrap();
    for _ in 0..2 {
        a.run_frame();
        jit.run_frame(&mut b);
    }
    assert!(same_state(&a, &b) && jit.stats().devices > 1000, "{:?}", jit.stats());
    let hits = a.bus.take_watch_hits();
    assert!(hits.len() > 1000 && hits.iter().any(|h| h.addr == 0xA0_0001), "{} accesses", hits.len());
    assert_eq!(hits, b.bus.take_watch_hits());
}
