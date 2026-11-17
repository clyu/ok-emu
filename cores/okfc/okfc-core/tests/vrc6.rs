//! Mappers 24 and 26 (VRC6a, VRC6b): PRG and CHR banking, the register lines that mapper 26
//! swaps, every $B003 layout of the pattern tables and the nametables (CIRAM and CHR) against
//! the nesdev wiki's tables, PRG-RAM enable, the IRQ counter (its timing in both modes, the
//! acknowledgement, and the lazy counting against a counter clocked in every cycle), the audio
//! channels as the speaker hears them, and save states. A program that changes the PPU banking
//! from its IRQ handler checks the batched renderer against dot-by-dot rendering.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::vrc6::Vrc6;
use okfc_core::mapper::{Mapper, MapperSnapshot, Nametable, PpuPage};

/// 8 KiB PRG-ROM banks of the test board (128 KiB).
const PRG_BANKS: usize = 16;
/// 1 KiB CHR-ROM pages (64 KiB).
const CHR_PAGES: usize = 64;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    mapper: u16,
    submapper: u8,
    /// 8 KiB of battery-backed PRG-RAM, like Madara.
    prg_ram: bool,
    /// 8 KiB of CHR-RAM instead of CHR-ROM.
    chr_ram: bool,
}

/// Like Akumajou Densetsu.
const VRC6A: Header = Header { mapper: 24, submapper: 0, prg_ram: false, chr_ram: false };
/// Like Madara and Esper Dream 2.
const VRC6B: Header = Header { mapper: 26, submapper: 0, prg_ram: true, chr_ram: false };

/// NES 2.0 image: 8 KiB PRG banks starting with their bank number, 1 KiB CHR pages with their
/// number in the first byte and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { (CHR_PAGES / 8) as u8 };
    let flags6 = (h.mapper as u8 & 0x0F) << 4 | u8::from(h.prg_ram) << 1;
    let flags7 = h.mapper as u8 & 0xF0 | 0x08;
    let nvram = if h.prg_ram { 0x70 } else { 0 };
    let chr_ram = if h.chr_ram { 0x07 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom, flags6, flags7];
    img.extend_from_slice(&[h.submapper << 4, 0, nvram, chr_ram, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    if !h.chr_ram {
        for page in 0..CHR_PAGES {
            img.push(page as u8);
            img.extend((1..0x400u32).map(|i| (i.wrapping_mul(29) ^ (i >> 4) ^ (page as u32 * 13)) as u8));
        }
    }
    img
}

/// PRG with bank markers and vectors pointing at an endless loop at $E001.
fn idle_prg() -> Vec<u8> {
    let mut prg = vec![0xEA; PRG_BANKS * 0x2000];
    for b in 0..PRG_BANKS {
        prg[b * 0x2000] = b as u8;
    }
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last + 1..last + 4].copy_from_slice(&[0x4C, 0x01, 0xE0]); // $E001: JMP $E001
    prg[last + 0x1FFA..].copy_from_slice(&[0x01, 0xE0, 0x01, 0xE0, 0x01, 0xE0]);
    prg
}

fn console(h: Header) -> Nes {
    Nes::new(&Cartridge::from_bytes(&image(h, &idle_prg())).unwrap()).unwrap()
}

/// Where a register of mapper 24 (`addr`) is on the board `h`: mapper 26 swaps A0 and A1.
fn reg(h: Header, addr: u16) -> u16 {
    if h.mapper == 26 { addr & !3 | (addr & 1) << 1 | (addr >> 1 & 1) } else { addr }
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &Vrc6 {
    match &nes.bus.mapper {
        Mapper::Vrc6(m) => m,
        _ => panic!("not a VRC6 board"),
    }
}

/// PPU memory as the PPU sees it.
fn ppu_peek(nes: &Nes, addr: u16) -> u8 {
    nes.bus.ppu.peek_vram(&nes.bus.mapper, addr)
}

/// Bank markers at $8000, $A000, $C000 and $E000.
fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
}

/// CHR page visible in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|i| ppu_peek(nes, i as u16 * 0x400))
}

/// Set R0-R7.
fn chr_registers(nes: &mut Nes, h: Header, values: [u8; 8]) {
    for (i, v) in values.into_iter().enumerate() {
        let addr = if i < 4 { 0xD000 } else { 0xE000 } + (i as u16 & 3);
        write(nes, reg(h, addr), v);
    }
}

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks() {
    for h in [VRC6A, VRC6B] {
        let mut nes = console(h);
        assert_eq!(nes.bus.mapper.number(), h.mapper);
        assert_eq!(prg_windows(&nes), [0, 1, 0, 15], "power-on");
        write(&mut nes, 0x8000, 3);
        write(&mut nes, 0xC000, 9);
        assert_eq!(prg_windows(&nes), [6, 7, 9, 15]);
        // The registers repeat over their 4 KiB, and wrap at the image size.
        write(&mut nes, 0x8FFE, 0x0D);
        write(&mut nes, 0xCA53, 0x1C);
        assert_eq!(prg_windows(&nes), [10, 11, 12, 15]);
        // The upper bits are not stored.
        write(&mut nes, 0x8001, 0xF2);
        write(&mut nes, 0xC002, 0xE5);
        assert_eq!(prg_windows(&nes), [4, 5, 5, 15]);
        assert_eq!((board(&nes).state().prg_16k, board(&nes).state().prg_8k), (2, 5));
    }
}

#[test]
fn chr_registers_and_the_swapped_lines() {
    for h in [VRC6A, VRC6B] {
        let mut nes = console(h);
        assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on");
        chr_registers(&mut nes, h, [10, 11, 12, 13, 50, 51, 52, 53]);
        assert_eq!(chr_windows(&nes), [10, 11, 12, 13, 50, 51, 52, 53], "mapper {}", h.mapper);
        // Banks wrap at the CHR size.
        write(&mut nes, reg(h, 0xD000), 64 + 9);
        assert_eq!(chr_windows(&nes)[0], 9);
    }
    // The raw addresses: mapper 26 has R1 at $D002 and R2 at $D001, the IRQ control at $F002
    // and the acknowledgement at $F001.
    let mut a = console(VRC6A);
    let mut b = console(VRC6B);
    for nes in [&mut a, &mut b] {
        write(nes, 0xD001, 21);
        write(nes, 0xD002, 22);
        write(nes, 0xE001, 41);
        write(nes, 0xE002, 42);
    }
    assert_eq!(chr_windows(&a)[..7], [0, 21, 22, 3, 4, 41, 42]);
    assert_eq!(chr_windows(&b)[..7], [0, 22, 21, 3, 4, 42, 41]);
    for nes in [&mut a, &mut b] {
        write(nes, 0xF000, 0xF0);
        write(nes, 0xF001, 0x06);
    }
    assert!(a.bus.mapper.cpu_irq_cycle().is_some(), "mapper 24 control at $F001");
    assert!(b.bus.mapper.cpu_irq_cycle().is_none(), "mapper 26 acknowledge at $F001");
    write(&mut b, 0xF002, 0x06);
    assert!(b.bus.mapper.cpu_irq_cycle().is_some(), "mapper 26 control at $F002");
}

/// Pattern windows of each banking mode (bits 0-1 of $B003) as registers R0-R7, with `true`
/// for the 2 KiB windows.
const PATTERN_LAYOUTS: [[(usize, bool); 8]; 4] = [
    [(0, false), (1, false), (2, false), (3, false), (4, false), (5, false), (6, false), (7, false)],
    [(0, true), (0, true), (1, true), (1, true), (2, true), (2, true), (3, true), (3, true)],
    [(0, false), (1, false), (2, false), (3, false), (4, true), (4, true), (5, true), (5, true)],
    [(0, false), (1, false), (2, false), (3, false), (4, true), (4, true), (5, true), (5, true)],
];

/// A nametable's 1 KiB of CHR as the wiki's tables give it: a register and its bit 0, which
/// the board replaces with 0 or 1 in some layouts.
#[derive(Debug, Clone, Copy)]
struct Nt(usize, Option<u8>);

const fn r(n: usize) -> Nt {
    Nt(n, None)
}
const fn even(n: usize) -> Nt {
    Nt(n, Some(0))
}
const fn odd(n: usize) -> Nt {
    Nt(n, Some(1))
}

/// The nametables by $B003 & $F with bit 5 clear: the register's bit 0 stays.
const NAMETABLES_REGISTER_A10: [[Nt; 4]; 16] = {
    let h = [r(6), r(6), r(7), r(7)];
    let v = [r(6), r(7), r(6), r(7)];
    let four = [r(4), r(5), r(6), r(7)];
    [h, four, v, v, v, four, h, h, h, four, v, v, v, four, h, h]
};

/// The nametables by $B003 & $F with bit 5 set (modes 0-3 of the wiki).
const NAMETABLES_PPU_A10: [[Nt; 4]; 16] = [
    [even(6), odd(6), even(7), odd(7)],
    [r(4), r(5), r(6), r(7)],
    [r(6), r(7), r(6), r(7)],
    [even(6), even(7), odd(6), odd(7)],
    [even(6), even(7), odd(6), odd(7)],
    [r(4), r(5), r(6), r(7)],
    [r(6), r(6), r(7), r(7)],
    [even(6), odd(6), even(7), odd(7)],
    [even(6), even(6), even(7), even(7)],
    [r(4), r(5), r(6), r(7)],
    [r(6), r(7), r(6), r(7)],
    [odd(6), odd(7), odd(6), odd(7)],
    [odd(6), odd(7), odd(6), odd(7)],
    [r(4), r(5), r(6), r(7)],
    [r(6), r(6), r(7), r(7)],
    [even(6), even(6), even(7), even(7)],
];

#[test]
fn every_ppu_banking_style_matches_the_wiki() {
    // Registers with both values of bit 0, inside the 64 KiB of CHR.
    let regs = [0x11u8, 0x22, 0x33, 0x04, 0x15, 0x26, 0x38, 0x0B];
    for h in [VRC6A, VRC6B] {
        let mut nes = console(h);
        chr_registers(&mut nes, h, regs);
        for mode in 0..=0xFFu8 {
            write(&mut nes, 0xB003, mode);
            let ppu_a10 = mode & 0x20 != 0;
            let expected: [u8; 8] = std::array::from_fn(|w| {
                let (reg, wide) = PATTERN_LAYOUTS[usize::from(mode & 3)][w];
                if wide && ppu_a10 { regs[reg] & !1 | (w & 1) as u8 } else { regs[reg] }
            });
            assert_eq!(chr_windows(&nes), expected, "patterns, $B003 = ${mode:02X}");

            let table = if ppu_a10 { NAMETABLES_PPU_A10 } else { NAMETABLES_REGISTER_A10 };
            for (n, Nt(reg, a10)) in table[usize::from(mode & 0x0F)].into_iter().enumerate() {
                let bank = a10.map_or(regs[reg], |a10| regs[reg] & !1 | a10);
                let addr = 0x2000 + n as u16 * 0x400;
                if mode & 0x10 != 0 {
                    assert_eq!(nes.bus.mapper.nametable(n as u16), Nametable::Board);
                    assert_eq!(ppu_peek(&nes, addr), bank, "CHR nametable {n}, $B003 = ${mode:02X}");
                    assert_eq!(board(&nes).ppu_page(8 + n), PpuPage::Chr(u32::from(bank) * 0x400));
                } else {
                    let page = Nametable::Ciram(bank & 1);
                    assert_eq!(nes.bus.mapper.nametable(n as u16), page, "nametable {n}, $B003 = ${mode:02X}");
                }
            }
            assert_eq!(nes.bus.mapper.paged_view().is_some(), mode & 0x10 != 0);
        }
    }
}

#[test]
fn mirroring_of_the_commercial_games() {
    let mut nes = console(VRC6A);
    for (mode, mirroring) in [
        (0x20, Mirroring::Vertical),
        (0x24, Mirroring::Horizontal),
        (0x28, Mirroring::SingleScreenLow),
        (0x2C, Mirroring::SingleScreenHigh),
        (0xA4, Mirroring::Horizontal),
    ] {
        write(&mut nes, 0xB003, mode);
        assert_eq!(nes.bus.mapper.mirroring(), mirroring, "$B003 = ${mode:02X}");
        assert!(nes.bus.mapper.paged_view().is_none());
    }
    write(&mut nes, 0xB003, 0x30);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::FourScreen, "CHR nametables");
}

#[test]
fn chr_ram_in_the_nametables() {
    let h = Header { chr_ram: true, ..VRC6A };
    let mut nes = console(h);
    chr_registers(&mut nes, h, [0, 1, 2, 3, 4, 5, 6, 7]);
    write(&mut nes, 0xB003, 0x31); // mode 1: R4-R7 map the nametables (CHR-RAM pages 4-7)
    for n in 0..4u16 {
        write(&mut nes, 0x2006, 0x20 + 4 * n as u8);
        write(&mut nes, 0x2006, 0x10);
        write(&mut nes, 0x2007, 0x70 + n as u8);
    }
    for n in 0..4 {
        assert_eq!(nes.bus.mapper.chr_peek((4 + n) * 0x400 + 0x10), 0x70 + n as u8);
        assert_eq!(ppu_peek(&nes, 0x2010 + n as u16 * 0x400), 0x70 + n as u8, "nametable {n}");
    }
    // Back to mode 0 and CIRAM: R4-R7 show in the pattern tables, and the nametables are the
    // PPU's own RAM, which the writes did not reach.
    write(&mut nes, 0xB003, 0x20);
    for n in 0..4 {
        assert_eq!(ppu_peek(&nes, 0x1010 + n * 0x400), 0x70 + n as u8, "pattern window {}", 4 + n);
    }
    assert_eq!(ppu_peek(&nes, 0x2010), 0);
}

#[test]
fn prg_ram_follows_b003_bit_7() {
    let mut nes = console(VRC6B);
    let open_bus = |nes: &mut Nes| {
        // The read of the operand leaves its high byte on the bus.
        nes.bus.read_access(0x0000);
        nes.bus.read_access(0x6000)
    };
    write(&mut nes, 0x6000, 0x5A);
    assert_ne!(open_bus(&mut nes), 0x5A, "disabled at power-on");
    write(&mut nes, 0xB003, 0xA0);
    write(&mut nes, 0x6000, 0x5A);
    write(&mut nes, 0x7FFF, 0xA5);
    assert_eq!([nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)], [0x5A, 0xA5]);
    // Disabled again: reads are open bus, writes are lost, the contents stay.
    write(&mut nes, 0xB003, 0x20);
    write(&mut nes, 0x6000, 0x11);
    assert_eq!(nes.bus.arena.peek(0x6000), Some(0x5A));
    write(&mut nes, 0xB003, 0xA0);
    assert_eq!(nes.bus.read_access(0x6000), 0x5A);
    // The battery keeps it.
    let data = nes.battery_ram();
    assert_eq!((data.len(), data[0], data[0x1FFF]), (0x2000, 0x5A, 0xA5));
    // No PRG-RAM: open bus whatever $B003 says.
    let mut none = console(VRC6A);
    write(&mut none, 0xB003, 0xA0);
    write(&mut none, 0x6000, 0x5A);
    assert_eq!(none.bus.arena.peek(0x6000), None);
    assert!(none.battery_ram().is_empty());
}

#[test]
fn unsupported_headers_are_rejected() {
    let make = |h: Header, prg_banks: usize| Cartridge::from_bytes(&image(h, &vec![0; prg_banks * 0x2000])).unwrap();
    for banks in [2usize, 4, 8, 16, 32] {
        assert!(Mapper::new(&make(VRC6A, banks)).is_ok(), "{} KiB", banks * 8);
    }
    for banks in [6usize, 64] {
        let err = Mapper::new(&make(VRC6B, banks)).unwrap_err();
        assert!(err.to_string().contains("VRC6 PRG-ROM"), "{} KiB: {err}", banks * 8);
    }
    let err = Mapper::new(&make(Header { submapper: 1, ..VRC6A }, 4)).unwrap_err();
    assert!(err.to_string().contains("submapper"), "{err}");
}

// ---------------------------------------------------------------------- IRQ counter

/// Run CPU cycles (no instructions) until the board's IRQ output is high; returns how many
/// cycles that took, counting the current one.
fn cycles_until_irq(nes: &mut Nes, limit: u64) -> Option<u64> {
    let start = nes.cycles();
    while nes.cycles() - start < limit {
        nes.bus.end_cycle();
        if nes.bus.mapper.irq_line() {
            return Some(nes.cycles() - start);
        }
    }
    None
}

#[test]
fn cycle_mode_counts_cpu_cycles() {
    for h in [VRC6A, VRC6B] {
        for latch in [0xFFu8, 0xFE, 0x80, 0x00] {
            let mut nes = console(h);
            nes.bus.end_cycle();
            write(&mut nes, reg(h, 0xF000), latch);
            write(&mut nes, reg(h, 0xF001), 0x04);
            assert_eq!(cycles_until_irq(&mut nes, 1000), None, "${latch:02X}: not enabled");
            // The cycles after the write count; the CPU sees the IRQ at the end of the one
            // that finds $FF.
            write(&mut nes, reg(h, 0xF001), 0x06);
            let period = 256 - u64::from(latch);
            assert_eq!(cycles_until_irq(&mut nes, 1000), Some(period + 1), "${latch:02X}");
            // It stays asserted while the counter goes on from the latch.
            for _ in 0..period / 2 {
                nes.bus.end_cycle();
            }
            assert!(nes.bus.mapper.irq_line());
        }
    }
}

#[test]
fn scanline_mode_divides_by_113_and_two_thirds() {
    let h = VRC6A;
    let mut nes = console(h);
    write(&mut nes, 0xF000, 0xFF);
    write(&mut nes, 0xF001, 0x03); // scanline mode, enabled, enabled again by acknowledgements
    let mut gaps = Vec::new();
    for _ in 0..6 {
        gaps.push(cycles_until_irq(&mut nes, 1000).expect("IRQ"));
        write(&mut nes, 0xF002, 0x00);
    }
    // 114, 114, 113 cycles apart; the first count includes the write's cycle.
    assert_eq!(gaps, [115, 114, 113, 114, 114, 113]);
    // 256 - latch lines: about a frame for $1A, $10 lines later than for $2A.
    write(&mut nes, 0xF000, 0x1A);
    write(&mut nes, 0xF001, 0x02);
    let frame = cycles_until_irq(&mut nes, 40_000).expect("IRQ");
    assert_eq!(frame, (230 * 341u64).div_ceil(3) + 1);
}

#[test]
fn acknowledgement_copies_a_into_e() {
    let h = VRC6B;
    let mut nes = console(h);
    write(&mut nes, reg(h, 0xF000), 0xF0);
    // A clear: the acknowledgement stops the counter.
    write(&mut nes, reg(h, 0xF001), 0x06);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(17));
    write(&mut nes, reg(h, 0xF002), 0x00);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 1000), None);
    // A set: it counts on from where it was, without a reload.
    write(&mut nes, reg(h, 0xF001), 0x05); // A and M, but not E: no reload
    assert_eq!(board(&nes).state().irq.counter, 0xF0 + 1, "one clock after the IRQ's");
    write(&mut nes, reg(h, 0xF002), 0x00);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(16));
    // A control write acknowledges too.
    write(&mut nes, reg(h, 0xF001), 0x00);
    assert!(!nes.bus.mapper.irq_line());
}

// ---------------------------------------------------------------------- audio

fn energy(samples: &[f32]) -> f32 {
    samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32
}

/// Run a frame to let the console's filters settle, and the energy of the next one.
fn energy_of_next_frames(nes: &mut Nes, settle: usize) -> f32 {
    for _ in 0..settle {
        nes.run_frame();
    }
    nes.take_audio();
    nes.run_frame();
    energy(&nes.take_audio())
}

#[test]
fn channels_are_heard() {
    for h in [VRC6A, VRC6B] {
        let mut nes = console(h);
        assert!(energy_of_next_frames(&mut nes, 1) < 1e-9, "mapper {}: silent at power-on", h.mapper);
        let mut loudness = Vec::new();
        // Pulse 1 at volume 15 and half duty, pulse 2 at volume 10 and a quarter, the
        // sawtooth at its loudest rate.
        for (base, v) in [(0x9000u16, 0x7F), (0xA000, 0x3A), (0xB000, 0x2A)] {
            write(&mut nes, reg(h, base), v);
            write(&mut nes, reg(h, base + 1), 0xFF);
            write(&mut nes, reg(h, base + 2), 0x81);
            loudness.push(energy_of_next_frames(&mut nes, 3));
            write(&mut nes, reg(h, base + 2), 0x01);
            let rest = energy_of_next_frames(&mut nes, 30);
            assert!(rest < 1e-7, "mapper {}: ${base:04X} silent once disabled ({rest})", h.mapper);
        }
        assert!(loudness.iter().all(|&e| e > 1e-4), "mapper {}: {loudness:?}", h.mapper);
        assert!(loudness[0] > loudness[1], "mapper {}: {loudness:?}", h.mapper);
    }
}

// ---------------------------------------------------------------------- IRQ program

/// Tiny 6502 assembler: raw opcodes plus labels for branches and jumps.
struct Asm {
    base: u16,
    code: Vec<u8>,
    labels: HashMap<&'static str, u16>,
    fixups: Vec<(usize, &'static str, bool)>,
}

impl Asm {
    fn new(base: u16) -> Self {
        Self { base, code: Vec::new(), labels: HashMap::new(), fixups: Vec::new() }
    }

    fn label(&mut self, name: &'static str) -> &mut Self {
        self.labels.insert(name, self.base + self.code.len() as u16);
        self
    }

    fn op(&mut self, bytes: &[u8]) -> &mut Self {
        self.code.extend_from_slice(bytes);
        self
    }

    fn abs(&mut self, opcode: u8, addr: u16) -> &mut Self {
        self.op(&[opcode, addr as u8, (addr >> 8) as u8])
    }

    /// Relative branch to `label`.
    fn branch(&mut self, opcode: u8, label: &'static str) -> &mut Self {
        self.fixups.push((self.code.len() + 1, label, true));
        self.op(&[opcode, 0])
    }

    /// JMP to `label`.
    fn jump(&mut self, label: &'static str) -> &mut Self {
        self.fixups.push((self.code.len() + 1, label, false));
        self.op(&[JMP, 0, 0])
    }

    fn finish(mut self) -> (Vec<u8>, HashMap<&'static str, u16>) {
        for &(at, label, relative) in &self.fixups {
            let target = self.labels[label];
            if relative {
                let next = self.base + at as u16 + 1;
                let delta = target.wrapping_sub(next) as i16;
                assert!((-128..=127).contains(&delta), "branch to {label} out of range");
                self.code[at] = delta as u8;
            } else {
                self.code[at..at + 2].copy_from_slice(&target.to_le_bytes());
            }
        }
        (self.code, self.labels)
    }
}

const LDA_IMM: u8 = 0xA9;
const LDA_ABS: u8 = 0xAD;
const LDA_ABS_X: u8 = 0xBD;
const LDA_ZP: u8 = 0xA5;
const STA_ABS: u8 = 0x8D;
const STA_ABS_X: u8 = 0x9D;
const BIT_ABS: u8 = 0x2C;
const AND_IMM: u8 = 0x29;
const EOR_IMM: u8 = 0x49;
const INC_ZP: u8 = 0xE6;
const TAX: u8 = 0xAA;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler changes the PPU banking style (CHR in the nametables among them) and
    /// R0, R6 and R7, so the picture depends on the IRQ timing.
    pub const BANKS: u8 = 0x01;
    /// The main loop switches PRG banks, writes PRG-RAM and changes a pulse's period.
    pub const PORTS: u8 = 0x02;
}

/// $B003 values that the IRQ handler goes through: all four banking modes, both A10 styles,
/// CHR nametables, and PRG-RAM enabled.
const STYLES: [u8; 16] =
    [0xA0, 0xA4, 0xB0, 0xB4, 0xA8, 0xAC, 0xA1, 0xB1, 0xA2, 0xB6, 0xA3, 0xB7, 0x80, 0x94, 0x8B, 0xBF];

/// A program that renders all four nametables (scrolled to their corner), with sprites. Its
/// NMI handler sets $B003 to $A0 and starts the IRQ counter with `latch` and `control`; IRQs
/// are counted at $12 (frames at $11) and acknowledged. Its main loop stores what it reads
/// at $0300-$0302.
fn irq_program(h: Header, latch: u8, control: u8, flags: u8) -> Cartridge {
    const CFG: u16 = 0xFFF0; // latch, control, flags
    const STYLE_TABLE: u16 = 0xFFE0;
    let reg = |addr| reg(h, addr);
    let mut a = Asm::new(0xE010);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.op(&[LDA_IMM, 0x40]).abs(STA_ABS, 0x4017); // no APU frame IRQ
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    for (i, addr) in [0xD000u16, 0xD001, 0xD002, 0xD003, 0xE000, 0xE001, 0xE002, 0xE003].into_iter().enumerate() {
        a.op(&[LDA_IMM, 8 + i as u8]).abs(STA_ABS, reg(addr));
    }
    a.op(&[LDA_IMM, 0xA0]).abs(STA_ABS, reg(0xB003));
    // All three audio channels on.
    for (addr, v) in [(0x9000u16, 0x7F), (0x9002, 0x81), (0xA000, 0x3A), (0xA001, 0x40), (0xA002, 0x80)] {
        a.op(&[LDA_IMM, v]).abs(STA_ABS, reg(addr));
    }
    for (addr, v) in [(0xB000u16, 0x0F), (0xB001, 0x80), (0xB002, 0x81), (0x9003, 0x00)] {
        a.op(&[LDA_IMM, v]).abs(STA_ABS, reg(addr));
    }
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("oam").abs(LDA_ABS_X, 0xFE00).abs(STA_ABS_X, 0x0200).op(&[0xE8]).branch(BNE, "oam");
    // A palette of distinct colours, so that the picture shows which tiles were fetched.
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00]);
    a.label("pal").op(&[0x8A]).abs(STA_ABS, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal");
    // Fill CIRAM with tiles 0-255 (and varied attributes).
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x08, 0xA2, 0x00]); // LDY #8 LDX #0: 8 x 256 bytes
    a.label("nt").op(&[0x8A]).abs(STA_ABS, 0x2007); // TXA
    a.op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt"); // INX, DEY
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000); // NMI on, sprites at $1000
    a.op(&[LDA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI

    a.label("main").op(&[INC_ZP, 0x10]);
    a.abs(LDA_ABS, CFG + 2).op(&[AND_IMM, flag::PORTS]).branch(BEQ, "main");
    a.op(&[LDA_ZP, 0x10, AND_IMM, 0x07]).abs(STA_ABS, reg(0x8000)).abs(LDA_ABS, 0x8000).abs(STA_ABS, 0x0300);
    a.op(&[LDA_ZP, 0x10, AND_IMM, 0x1F]).abs(STA_ABS, reg(0xC003)).abs(LDA_ABS, 0xC000).abs(STA_ABS, 0x0301);
    a.op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0x6010).abs(LDA_ABS, 0x6010).abs(STA_ABS, 0x0302);
    a.abs(STA_ABS, reg(0x9001));
    a.jump("main");

    a.label("nmi").op(&[0x48, INC_ZP, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    // Scrolled to the middle: all four nametables show.
    a.op(&[LDA_IMM, 128]).abs(STA_ABS, 0x2005).op(&[LDA_IMM, 120]).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000);
    a.op(&[LDA_IMM, 0xA0]).abs(STA_ABS, reg(0xB003)).op(&[LDA_IMM, 8]).abs(STA_ABS, reg(0xD000));
    a.abs(LDA_ABS, CFG).abs(STA_ABS, reg(0xF000)).abs(LDA_ABS, CFG + 1).abs(STA_ABS, reg(0xF001));
    a.op(&[0x68, 0x40]); // PLA RTI

    a.label("irq").op(&[0x48, 0x8A, 0x48, INC_ZP, 0x12]); // PHA TXA PHA INC $12
    a.abs(STA_ABS, reg(0xF002));
    a.abs(LDA_ABS, CFG + 2).op(&[AND_IMM, flag::BANKS]).branch(BEQ, "done");
    a.op(&[LDA_ZP, 0x12, AND_IMM, 0x0F, TAX]).abs(LDA_ABS_X, STYLE_TABLE).abs(STA_ABS, reg(0xB003));
    a.op(&[LDA_ZP, 0x12]).abs(STA_ABS, reg(0xD000));
    a.op(&[LDA_ZP, 0x12, 0x0A]).abs(STA_ABS, reg(0xE002)); // ASL A
    a.op(&[LDA_ZP, 0x12, EOR_IMM, 0x55]).abs(STA_ABS, reg(0xE003));
    a.label("done").op(&[0x68, 0xAA, 0x68, 0x40]); // PLA TAX PLA RTI
    let (code, labels) = a.finish();

    let mut prg = idle_prg();
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last + 0x10..last + 0x10 + code.len()].copy_from_slice(&code);
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8, (i * 13) as u8];
        prg[last + 0x1E00 + i * 4..][..4].copy_from_slice(&s);
    }
    prg[last + 0x1FE0..][..16].copy_from_slice(&STYLES);
    prg[last + 0x1FF0..][..3].copy_from_slice(&[latch, control, flags]);
    let vectors = [labels["nmi"], labels["reset"], labels["irq"]];
    for (i, v) in vectors.iter().enumerate() {
        prg[last + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    Cartridge::from_bytes(&image(h, &prg)).unwrap()
}

/// The board state with the counter as of now: the cycle up to which it was last clocked
/// depends on how often it was brought up to date, which the program cannot see.
fn board_view(nes: &Nes) -> String {
    let MapperSnapshot::Vrc6 { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
    state.irq = state.irq.at(nes.cycles());
    state.irq.synced = 0;
    format!("{state:?}")
}

/// Run `cart` with lazy counting and with the counter (and the PPU) caught up in every cycle;
/// both must behave identically. Returns whether the program took IRQs.
fn compare_with_lockstep(cart: &Cartridge, frames: u64, what: &str) -> bool {
    let mut lazy = Nes::new(cart).unwrap();
    let mut slow = Nes::new(cart).unwrap();
    slow.bus.set_ppu_lockstep(true);
    let mut irqs = false;
    for frame in 0..frames {
        lazy.run_frame();
        slow.run_frame();
        assert_eq!((lazy.cycles(), lazy.cpu), (slow.cycles(), slow.cpu), "{what}: frame {frame}: CPU differs");
        let ram = |n: &Nes| n.bus.arena.region_dump(Region::Ram);
        assert!(ram(&lazy) == ram(&slow), "{what}: frame {frame}: RAM differs");
        assert_eq!(board_view(&lazy), board_view(&slow), "{what}: frame {frame}: board differs");
        assert!(lazy.frame_buffer() == slow.frame_buffer(), "{what}: frame {frame}: pixels differ");
        irqs |= lazy.bus.peek(0x12) != 0;
    }
    irqs
}

/// The IRQ program variants: description, latch, control, flags.
const VARIANTS: &[(&str, u8, u8, u8)] = &[
    ("every 32 lines", 0xE0, 0x03, flag::BANKS),
    ("one-shot", 0x40, 0x02, flag::BANKS | flag::PORTS),
    ("every 256 cycles", 0x00, 0x07, flag::BANKS | flag::PORTS),
    ("every 7 lines", 0xF9, 0x03, flag::BANKS),
    ("IRQ storm", 0xFC, 0x07, flag::PORTS),
];

#[test]
fn lazy_counter_matches_one_clocked_every_cycle() {
    for h in [VRC6A, VRC6B] {
        for &(what, latch, control, flags) in VARIANTS {
            let what = format!("mapper {}, {what}", h.mapper);
            assert!(compare_with_lockstep(&irq_program(h, latch, control, flags), 8, &what), "{what}: no IRQs");
        }
    }
}

#[test]
fn batched_rendering_matches_dot_by_dot() {
    for h in [VRC6B, Header { chr_ram: true, ..VRC6A }] {
        for &(what, latch, control, flags) in VARIANTS {
            let cart = irq_program(h, latch, control, flags);
            let mut fast = Nes::new(&cart).unwrap();
            let mut slow = Nes::new(&cart).unwrap();
            slow.bus.ppu.fast_path = false;
            for frame in 0..8 {
                fast.run_frame();
                slow.run_frame();
                // $2002 reads may leave the batched PPU behind (it catches up when that matters).
                fast.bus.sync_ppu();
                slow.bus.sync_ppu();
                assert!(fast.frame_buffer() == slow.frame_buffer(), "{what}: frame {frame}: pixels differ");
                assert!(fast.save_state() == slow.save_state(), "{what}: frame {frame}: state differs");
            }
        }
    }
}

#[test]
fn irq_program_sees_the_board() {
    let cart = irq_program(VRC6B, 0xE0, 0x03, flag::BANKS | flag::PORTS);
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    // 262 lines a frame, an IRQ every 32 from the NMI on: 8 per frame.
    let (frames, irqs) = (nes.bus.peek(0x11), nes.bus.peek(0x12));
    assert!(frames >= 6 && irqs.abs_diff(frames.wrapping_mul(8)) <= 8, "frames {frames}, IRQs {irqs}");
    // The main loop sees its PRG banks and PRG-RAM.
    let x = nes.bus.peek(0x10).wrapping_sub(1);
    let seen = [nes.bus.peek(0x0300), nes.bus.peek(0x0301), nes.bus.peek(0x0302)];
    assert!(seen[0] < 16 && seen[0].is_multiple_of(2) && seen[1] < 16, "{seen:?}");
    assert!(seen[2].abs_diff(x) <= 1, "PRG-RAM: {seen:?}, loop count {x}");
    // The pictures differ with the banking changes.
    let plain = irq_program(VRC6B, 0xE0, 0x03, flag::PORTS);
    let mut other = Nes::new(&plain).unwrap();
    for _ in 0..10 {
        other.run_frame();
    }
    assert!(nes.frame_buffer() != other.frame_buffer());
}

#[test]
fn save_state_keeps_the_counter_and_the_banks() {
    let cart = irq_program(VRC6A, 0xF9, 0x03, flag::BANKS | flag::PORTS);
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..3 {
        nes.run_frame();
    }
    // In the middle of a frame, with the counter running.
    for _ in 0..3000 {
        nes.step();
    }
    let state = nes.save_state();
    let mut loaded = Nes::new(&cart).unwrap();
    loaded.load_state(&state).unwrap();
    assert_eq!(loaded.save_state(), state);
    assert_eq!(board_view(&loaded), board_view(&nes));
    for frame in 0..4 {
        nes.run_frame();
        loaded.run_frame();
        assert!(nes.save_state() == loaded.save_state(), "frame {frame}");
        assert!(nes.frame_buffer() == loaded.frame_buffer(), "frame {frame}");
    }
    // Power-on clears the registers.
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 1, 0, 15]);
    assert_eq!(board(&nes).state().ppu_mode, 0);
    assert!(!board(&nes).state().irq.enabled);
}
