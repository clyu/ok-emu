//! Mapper 65 (Irem H3001): the register decoding, PRG banking and its two layouts, CHR
//! banking, the mirroring, PRG-RAM, header checks, the CPU-cycle IRQ counter (its exact
//! timing, the stop at 0, the acknowledgements, and the lazy counting against a counter
//! clocked in every cycle), register writes while the PPU renders, in batches like dot by dot,
//! and save states, using synthetic cartridges.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::h3001::H3001;
use okfc_core::mapper::{Mapper, MapperSnapshot};

/// 8 KiB PRG-ROM banks of the test board (512 KiB, as many as the fixed banks $3E and $3F
/// imply).
const PRG_BANKS: usize = 64;
/// 1 KiB CHR-ROM banks (256 KiB, as many as the registers reach).
const CHR_BANKS: usize = 256;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    /// PRG-RAM in bytes (battery-backed if `battery`).
    prg_ram: usize,
    battery: bool,
    /// Vertical mirroring at power-on (else horizontal).
    vertical: bool,
    /// 8 KiB of CHR-RAM instead of CHR-ROM.
    chr_ram: bool,
}

/// Like the games: no PRG-RAM, CHR-ROM.
const PLAIN: Header = Header { prg_ram: 0, battery: false, vertical: false, chr_ram: false };
/// 8 KiB of battery-backed PRG-RAM, which no H3001 game has, but headers can ask for.
const BATTERY: Header = Header { prg_ram: 0x2000, battery: true, vertical: true, chr_ram: false };

/// NES 2.0 mapper 65 image: 8 KiB PRG banks starting with their bank number, 1 KiB CHR banks
/// with their number in the first byte and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { CHR_BANKS / 8 };
    let shift = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let (ram, nvram) = if h.battery { (0, shift(h.prg_ram)) } else { (shift(h.prg_ram), 0) };
    let flags6 = 0x10 | u8::from(h.battery) << 1 | u8::from(h.vertical);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom as u8, flags6, 0x48];
    img.extend_from_slice(&[0, 0, nvram << 4 | ram, if h.chr_ram { 0x07 } else { 0 }, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    if !h.chr_ram {
        for bank in 0..CHR_BANKS {
            img.push(bank as u8);
            img.extend((1..0x400u32).map(|i| (i.wrapping_mul(29) ^ (i >> 4) ^ (bank as u32 * 13)) as u8));
        }
    }
    img
}

/// PRG with bank markers and vectors pointing at an endless loop at $E001.
fn idle_prg(banks: usize) -> Vec<u8> {
    let mut prg = vec![0xEA; banks * 0x2000];
    for b in 0..banks {
        prg[b * 0x2000] = b as u8;
    }
    let last = (banks - 1) * 0x2000;
    prg[last + 1..last + 4].copy_from_slice(&[0x4C, 0x01, 0xE0]); // $E001: JMP $E001
    prg[last + 0x1FFA..].copy_from_slice(&[0x01, 0xE0, 0x01, 0xE0, 0x01, 0xE0]);
    prg
}

fn cart(h: Header, prg: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&image(h, prg)).unwrap()
}

fn console(h: Header) -> Nes {
    Nes::new(&cart(h, &idle_prg(PRG_BANKS))).unwrap()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &H3001 {
    match &nes.bus.mapper {
        Mapper::H3001(m) => m,
        _ => panic!("not an H3001 board"),
    }
}

/// Bank markers at $8000, $A000, $C000 and $E000.
fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
}

/// CHR bank visible in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|i| nes.bus.ppu.peek_vram(&nes.bus.mapper, i as u16 * 0x400))
}

/// Read `addr` with `open_bus` left on the data bus.
fn read_with_bus(nes: &mut Nes, addr: u16, open_bus: u8) -> u8 {
    nes.bus.open_bus = open_bus;
    nes.bus.read_access(addr)
}

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks_at_power_on() {
    // Games rely on $8000 and $A000 holding banks 0 and 1.
    let mut nes = console(PLAIN);
    assert_eq!(prg_windows(&nes), [0, 1, 62, 63]);
    let small = cart(PLAIN, &idle_prg(16));
    let mut nes2 = Nes::new(&small).unwrap();
    assert_eq!(prg_windows(&nes2), [0, 1, 14, 15], "128 KiB, like Spartan X 2");
    // So does the power button.
    write(&mut nes, 0x8000, 9);
    write(&mut nes, 0xA000, 10);
    write(&mut nes, 0x9000, 0x80);
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 1, 62, 63]);
    write(&mut nes2, 0x8000, 3);
    assert_eq!(prg_windows(&nes2), [3, 1, 14, 15]);
}

#[test]
fn prg_registers_switch_8000_and_a000() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x8000, 0x05);
    write(&mut nes, 0xA000, 0x2A);
    assert_eq!(prg_windows(&nes), [0x05, 0x2A, 62, 63]);
    // Each register covers its 4 KiB, and bank numbers wrap at the size of the image.
    write(&mut nes, 0x8FFF, 0x47);
    write(&mut nes, 0xA123, 0xFE);
    assert_eq!(prg_windows(&nes), [0x07, 0x3E, 62, 63]);
    assert_eq!(board(&nes).state().prg_banks, [0x47, 0xFE]);
    // Older documents' PRG register at $C000 does not exist, and nothing else is decoded up
    // there.
    for addr in [0xC000, 0xCFFF, 0xD000, 0xE000, 0xF000, 0xFFFF] {
        write(&mut nes, addr, 0x11);
    }
    assert_eq!(prg_windows(&nes), [0x07, 0x3E, 62, 63]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn layout_swaps_8000_and_c000() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x8000, 5);
    write(&mut nes, 0xA000, 6);
    // Bit 7: register $8000 switches $C000, and $8000 shows the second-to-last bank.
    write(&mut nes, 0x9000, 0x80);
    assert_eq!(prg_windows(&nes), [62, 6, 5, 63]);
    write(&mut nes, 0x8000, 9);
    assert_eq!(prg_windows(&nes), [62, 6, 9, 63]);
    // The other bits do nothing; Spartan X 2 writes $40 at reset and bit 0 elsewhere.
    write(&mut nes, 0x9000, 0x7F);
    assert_eq!(prg_windows(&nes), [9, 6, 62, 63]);
    assert_eq!(board(&nes).state().prg_layout, 0);
    write(&mut nes, 0x9000, 0xC1);
    assert_eq!(prg_windows(&nes), [62, 6, 9, 63]);
    // Smaller images fix their own second-to-last bank.
    let mut nes = Nes::new(&cart(PLAIN, &idle_prg(16))).unwrap();
    write(&mut nes, 0x9000, 0x80);
    assert_eq!(prg_windows(&nes), [14, 1, 0, 15]);
}

#[test]
fn chr_banks_take_eight_bits() {
    let mut nes = console(PLAIN);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on");
    let banks = [0x00, 0xFF, 0x80, 0x7F, 0x11, 0xA5, 0x5A, 0xC3];
    for (w, &b) in banks.iter().enumerate() {
        write(&mut nes, 0xB000 + w as u16, b);
    }
    assert_eq!(chr_windows(&nes), banks);
    assert_eq!(board(&nes).state().chr_banks, banks);
    // A2-A0 select the register, and A11-A3 are not decoded.
    write(&mut nes, 0xBFF8, 0x21);
    write(&mut nes, 0xB00F, 0x22);
    assert_eq!(chr_windows(&nes), [0x21, 0xFF, 0x80, 0x7F, 0x11, 0xA5, 0x5A, 0x22]);
    assert_eq!(prg_windows(&nes), [0, 1, 62, 63]);
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = console(Header { chr_ram: true, ..PLAIN });
    for w in 0..8u16 {
        write(&mut nes, 0xB000 + w, 7 - w as u8);
    }
    // 8 KiB: the bank numbers wrap at 8.
    write(&mut nes, 0xB007, 0xF8);
    for w in 0..8u16 {
        nes.bus.mapper.ppu_write(w * 0x400 + 1, 0xA0 + w as u8);
    }
    let page = |n: usize| nes.bus.mapper.chr_peek(n * 0x400 + 1);
    assert_eq!([page(7), page(6), page(1), page(0)], [0xA0, 0xA1, 0xA6, 0xA7]);
}

#[test]
fn mirroring() {
    let mut nes = console(PLAIN);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "the header's at power-on");
    assert_eq!(console(BATTERY).bus.mapper.mirroring(), Mirroring::Vertical, "the header's at power-on");
    // Bits 7-6: %00 vertical, %10 horizontal, %x1 one screen; the others do nothing.
    let expected = [
        (0x00, Mirroring::Vertical),
        (0x80, Mirroring::Horizontal),
        (0x40, Mirroring::SingleScreenLow),
        (0xC0, Mirroring::SingleScreenLow),
        (0x3F, Mirroring::Vertical),
        (0xBF, Mirroring::Horizontal),
    ];
    for (v, m) in expected {
        write(&mut nes, 0x9001, v);
        assert_eq!(nes.bus.mapper.mirroring(), m, "{v:02X}");
    }
    // $9009 is $9001 too; $9002 and $9007 are nothing.
    write(&mut nes, 0x9009, 0x00);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    write(&mut nes, 0x9002, 0x80);
    write(&mut nes, 0x9007, 0x80);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    // Writes to $2000 land in CIRAM where the mirroring says.
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2805), 0x77, "vertical");
    write(&mut nes, 0x9001, 0x40);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2C05), 0x77, "one screen, page 0");
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2406, 0x55);
    write(&mut nes, 0x9001, 0x00);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2006), 0x55);
}

#[test]
fn unsupported_headers_are_rejected() {
    let make = |prg: &[u8], h: Header| Nes::new(&cart(h, prg));
    // A power of two from 16 to 512 KiB of PRG-ROM.
    assert!(make(&idle_prg(128), PLAIN).is_err());
    assert!(make(&idle_prg(6), PLAIN).is_err());
    assert!(make(&idle_prg(2), PLAIN).is_ok());
    // At most 8 KiB of PRG-RAM.
    assert!(make(&idle_prg(16), Header { prg_ram: 0x8000, ..PLAIN }).is_err());
    assert!(make(&idle_prg(16), BATTERY).is_ok());
}

// ---------------------------------------------------------------------- $6000-$7FFF

#[test]
fn prg_ram_is_always_enabled() {
    let mut nes = console(BATTERY);
    write(&mut nes, 0x6000, 0x5A);
    write(&mut nes, 0x7FFF, 0xA5);
    for addr in [0x8000, 0x9000, 0x9001, 0x9003, 0xA000, 0xB000] {
        write(&mut nes, addr, 0);
    }
    assert_eq!([nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)], [0x5A, 0xA5]);
    assert_eq!(nes.battery_ram()[0x1FFF], 0xA5);
}

#[test]
fn missing_ram_is_open_bus() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x6000, 0x3C);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x61), 0x61);
    assert_eq!(prg_windows(&nes), [0, 1, 62, 63], "the write reached no register");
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

fn run_cycles(nes: &mut Nes, n: u64) {
    for _ in 0..n {
        nes.bus.end_cycle();
    }
}

fn counter(nes: &Nes) -> u16 {
    board(nes).irq_counter_at(nes.cycles())
}

fn set_reload(nes: &mut Nes, value: u16) {
    write(nes, 0x9006, value as u8);
    write(nes, 0x9005, (value >> 8) as u8);
}

/// Load `value` into the stopped counter and start it, as Spartan X 2 does.
fn start(nes: &mut Nes, value: u16) {
    write(nes, 0x9003, 0);
    set_reload(nes, value);
    write(nes, 0x9004, 0);
    write(nes, 0x9003, 0x80);
}

#[test]
fn counter_raises_the_irq_after_counter_cycles() {
    for value in [1u16, 2, 3, 0x100, 0x1234, 0xFFFF] {
        let mut nes = console(PLAIN);
        // The write cycle's clock comes before the enable; the next one sees the counter at
        // `value`, and the `value`th decrements it to 0. The CPU sees the IRQ at the end of
        // that cycle.
        start(&mut nes, value);
        assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(u64::from(value) + 1), "counter {value:04X}");
        // It stops at 0 and does not reload itself.
        run_cycles(&mut nes, 1000);
        assert_eq!(counter(&nes), 0, "counter {value:04X}");
        assert!(nes.bus.mapper.irq_line());
        assert_eq!(nes.bus.mapper.cpu_irq_cycle(), None);
    }
}

#[test]
fn counter_of_zero_never_raises_the_irq() {
    let mut nes = console(PLAIN);
    start(&mut nes, 0);
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), None);
    assert_eq!(counter(&nes), 0);
    // Nor does one that already reached 0, once acknowledged.
    start(&mut nes, 5);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(6));
    write(&mut nes, 0x9003, 0x80);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), None);
}

#[test]
fn irq_stays_asserted_until_9003_or_9004_is_written() {
    let mut nes = console(PLAIN);
    start(&mut nes, 0x10);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(0x11));
    // Neither the reload value nor any other register acknowledges it.
    set_reload(&mut nes, 0x20);
    for addr in [0x8000, 0x9000, 0x9001, 0x9002, 0x9007, 0xA000, 0xB000, 0xC000, 0xF000] {
        write(&mut nes, addr, 0);
    }
    assert!(nes.bus.mapper.irq_line());
    // $9003 does, whatever it writes, and leaves the counter at 0.
    write(&mut nes, 0x9003, 0x80);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 1000), None);
    // $9004 copies the reload value in, and the enabled counter runs again: the reload is the
    // write cycle's clock, as is an enable.
    write(&mut nes, 0x9004, 0);
    assert_eq!(counter(&nes), 0x20);
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x21));
    // A $9004 write acknowledges too.
    set_reload(&mut nes, 0x30);
    write(&mut nes, 0x9004, 0);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x31));
    // As does disabling the counter.
    write(&mut nes, 0x9003, 0);
    assert!(!nes.bus.mapper.irq_line());
}

#[test]
fn registers_decode_a2_a0_only() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x9FFE, 0x34); // $9006
    write(&mut nes, 0x900D, 0x12); // $9005
    write(&mut nes, 0x97F4, 0); // $9004
    assert_eq!(board(&nes).state().irq_reload, 0x1234);
    assert_eq!(counter(&nes), 0x1234);
    write(&mut nes, 0x9A3B, 0x80); // $9003
    assert!(board(&nes).state().irq_enabled);
    assert_eq!(cycles_until_irq(&mut nes, 0x2000), Some(0x1235));
}

#[test]
fn reload_value_leaves_the_running_counter_alone() {
    let mut nes = console(PLAIN);
    start(&mut nes, 1000);
    run_cycles(&mut nes, 101);
    assert_eq!(counter(&nes), 900);
    set_reload(&mut nes, 0x10);
    // The writes' cycle counted.
    assert_eq!(counter(&nes), 899);
    assert_eq!(board(&nes).state().irq_reload, 0x10);
    assert_eq!(cycles_until_irq(&mut nes, 2000), Some(899 + 1));
}

#[test]
fn counter_holds_while_disabled() {
    let mut nes = console(PLAIN);
    // Loaded while disabled, it does not count.
    set_reload(&mut nes, 500);
    write(&mut nes, 0x9004, 0);
    assert_eq!(cycles_until_irq(&mut nes, 2000), None);
    assert_eq!(counter(&nes), 500);
    write(&mut nes, 0x9003, 0x80);
    run_cycles(&mut nes, 11);
    // Disabled again: the write cycle counted.
    write(&mut nes, 0x9003, 0x7F);
    assert_eq!(counter(&nes), 489);
    assert_eq!(cycles_until_irq(&mut nes, 2000), None);
    assert_eq!(counter(&nes), 489);
    // Enabled again, it goes on from there.
    write(&mut nes, 0x9003, 0xFF);
    assert_eq!(cycles_until_irq(&mut nes, 2000), Some(490));
}

#[test]
fn reload_while_counting_restarts_the_count() {
    let mut nes = console(PLAIN);
    start(&mut nes, 1000);
    run_cycles(&mut nes, 300);
    set_reload(&mut nes, 50);
    write(&mut nes, 0x9004, 0);
    assert_eq!(counter(&nes), 50);
    assert_eq!(cycles_until_irq(&mut nes, 2000), Some(51));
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
const LDA_ZP: u8 = 0xA5;
const STA_ABS: u8 = 0x8D;
const STA_ABS_X: u8 = 0x9D;
const BIT_ABS: u8 = 0x2C;
const AND_IMM: u8 = 0x29;
const ASL: u8 = 0x0A;
const INC_ZP: u8 = 0xE6;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler writes a short reload value and copies it into the still enabled
    /// counter at $9004 (several IRQs per frame); otherwise it acknowledges at $9003, which
    /// leaves the counter at 0 until the next NMI starts it.
    pub const REARM: u8 = 0x01;
    /// The IRQ handler switches the background's first CHR bank and the mirroring (the
    /// picture depends on the IRQ timing).
    pub const CHR: u8 = 0x04;
    /// The main loop switches the PRG bank at $8000 or $C000 and the layout, and reads both
    /// windows and PRG-RAM.
    pub const PRG: u8 = 0x08;
    /// The main loop turns the counter on and off while it runs (which also acknowledges).
    pub const TOGGLE: u8 = 0x10;
}

/// A program that renders, starts the IRQ counter at `start` in every NMI and counts IRQs at
/// $12 (frames at $11).
fn irq_program(h: Header, start: u16, reload: u8, flags: u8) -> Cartridge {
    const CFG: u16 = 0xFFF0; // start low, start high, reload, flags
    let mut a = Asm::new(0xE000);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.op(&[LDA_IMM, 0x40]).abs(STA_ABS, 0x4017); // no APU frame IRQ
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("copy").abs(0xBD, 0xFE00).abs(STA_ABS_X, 0x0200).op(&[0xE8]).branch(BNE, "copy"); // OAM table
    // A palette of distinct colours, so that the picture shows which tiles were fetched.
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00]);
    a.label("pal").op(&[0x8A]).abs(STA_ABS, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal");
    // Different tiles in the two CIRAM pages (vertical mirroring), so that the one-screen mode
    // shows.
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x9001);
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x08, 0xA2, 0x00]); // LDY #8 LDX #0: 8 x 256 bytes
    a.label("nt").op(&[0x8A, 0xC0, 0x05, 0x6A]).abs(STA_ABS, 0x2007); // TXA CPY #5 ROR A
    a.op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt"); // INX, DEY
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000); // NMI on, sprites at $1000
    a.op(&[LDA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI
    a.label("main").op(&[INC_ZP, 0x10]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PRG]).branch(BEQ, "no_prg");
    // The loop count picks the bank (bits 0-2) and the layout (bit 7).
    a.op(&[LDA_ZP, 0x10, AND_IMM, 7]).abs(STA_ABS, 0x8000);
    a.op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0x9000);
    a.abs(LDA_ABS, 0x8000).abs(STA_ABS, 0x0300).abs(LDA_ABS, 0xC000).abs(STA_ABS, 0x0301);
    a.abs(LDA_ABS, 0x6123).abs(STA_ABS, 0x0302).op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0x6123);
    a.label("no_prg").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::TOGGLE]).branch(BEQ, "main");
    // Bit 7 from bit 0 of the loop count.
    a.op(&[LDA_ZP, 0x10, 0x4A, 0x6A]).abs(STA_ABS, 0x9003); // LSR ROR
    a.jump("main");

    a.label("nmi").op(&[0x48, INC_ZP, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x9003); // stop
    a.abs(STA_ABS, 0xB000).abs(STA_ABS, 0x9001); // CHR bank 0, vertical
    a.abs(LDA_ABS, CFG).abs(STA_ABS, 0x9006).abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x9005);
    a.abs(STA_ABS, 0x9004).op(&[LDA_IMM, 0x80]).abs(STA_ABS, 0x9003); // load, start
    a.op(&[0x68, 0x40]); // PLA RTI

    a.label("irq").op(&[0x48, INC_ZP, 0x12]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::REARM]).branch(BEQ, "ack");
    a.abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0x9006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x9005);
    a.abs(STA_ABS, 0x9004).jump("irq_chr");
    a.label("ack").op(&[LDA_IMM, 0x80]).abs(STA_ABS, 0x9003);
    a.label("irq_chr").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::CHR]).branch(BEQ, "done");
    a.op(&[LDA_ZP, 0x12]).abs(STA_ABS, 0xB000);
    a.op(&[ASL, ASL, ASL, ASL, ASL, ASL]).abs(STA_ABS, 0x9001); // bits 0-1 to 6-7
    a.label("done").op(&[0x68, 0x40]); // PLA RTI
    let (code, labels) = a.finish();

    let mut prg = idle_prg(PRG_BANKS);
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8, (i * 13) as u8];
        prg[last + 0x1E00 + i * 4..][..4].copy_from_slice(&s);
    }
    prg[last + 0x1FF0..][..4].copy_from_slice(&[start as u8, (start >> 8) as u8, reload, flags]);
    let vectors = [labels["nmi"], labels["reset"], labels["irq"]];
    for (i, v) in vectors.iter().enumerate() {
        prg[last + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    cart(h, &prg)
}

/// The board state with the counter as of now: the cycle up to which it was last clocked
/// depends on how often it was brought up to date, which the program cannot see.
fn board_view(nes: &Nes) -> String {
    let MapperSnapshot::H3001 { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
    state.irq_counter = board(nes).irq_counter_at(nes.cycles());
    state.irq_synced = 0;
    format!("{state:?}")
}

/// Run `cart` with lazy counting and with the counter (and the PPU) caught up in every cycle;
/// both must behave identically. Returns the IRQs that the program took.
fn compare_with_lockstep(cart: &Cartridge, frames: u64, what: &str) -> u8 {
    let mut lazy = Nes::new(cart).unwrap();
    let mut slow = Nes::new(cart).unwrap();
    slow.bus.set_ppu_lockstep(true);
    for frame in 0..frames {
        lazy.run_frame();
        slow.run_frame();
        assert_eq!((lazy.cycles(), lazy.cpu), (slow.cycles(), slow.cpu), "{what}: frame {frame}: CPU differs");
        let ram = |n: &Nes| [n.bus.arena.region_dump(Region::Ram), n.bus.arena.region_dump(Region::PrgRam)];
        assert!(ram(&lazy) == ram(&slow), "{what}: frame {frame}: RAM differs");
        assert_eq!(board_view(&lazy), board_view(&slow), "{what}: frame {frame}: board differs");
        assert!(lazy.frame_buffer() == slow.frame_buffer(), "{what}: frame {frame}: pixels differ");
    }
    lazy.bus.peek(0x12)
}

#[test]
fn lazy_counter_matches_one_clocked_every_cycle() {
    use flag::*;
    let variants: &[(&str, Header, u16, u8, u8)] = &[
        ("one IRQ per frame", PLAIN, 6000, 0, CHR | PRG),
        ("re-armed", BATTERY, 2000, 150, REARM | CHR | PRG),
        ("IRQ storm", PLAIN, 1, 1, REARM | CHR),
        ("never", PLAIN, 0, 0, CHR | PRG),
        ("toggled", PLAIN, 3000, 255, REARM | CHR | TOGGLE),
        ("toggled, once per frame", BATTERY, 700, 0, CHR | PRG | TOGGLE),
    ];
    for &(what, h, start, reload, flags) in variants {
        let irqs = compare_with_lockstep(&irq_program(h, start, reload, flags), 8, what);
        assert_eq!(irqs == 0, start == 0, "{what}: {irqs} IRQs");
    }
}

#[test]
fn irq_program_takes_one_irq_per_frame() {
    let cart = irq_program(PLAIN, 6000, 0, flag::CHR);
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    let (frames, irqs) = (nes.bus.peek(0x11), nes.bus.peek(0x12));
    assert!(frames >= 6 && irqs.abs_diff(frames) <= 1, "frames {frames}, IRQs {irqs}");
}

#[test]
fn save_state_keeps_the_running_counter() {
    let cart = irq_program(BATTERY, 2500, 120, flag::REARM | flag::CHR | flag::PRG);
    let mut nes = Nes::new(&cart).unwrap();
    // The program takes some 3 frames to start the counter.
    for _ in 0..5 {
        nes.run_frame();
    }
    // In the middle of a frame, with the counter running.
    for _ in 0..3000 {
        nes.step();
    }
    assert!(board(&nes).state().irq_enabled);
    let state = nes.save_state();
    let mut loaded = Nes::new(&cart).unwrap();
    loaded.load_state(&state).unwrap();
    assert_eq!(loaded.save_state(), state);
    for frame in 0..4 {
        nes.run_frame();
        loaded.run_frame();
        assert!(nes.save_state() == loaded.save_state(), "frame {frame}");
    }
}

#[test]
fn save_state_restores_the_registers() {
    let mut nes = console(PLAIN);
    for (addr, value) in [(0x8000, 5), (0xA000, 6), (0x9000, 0x80), (0x9001, 0x80), (0xB003, 0x33)] {
        write(&mut nes, addr, value);
    }
    let state = nes.save_state();
    for (addr, value) in [(0x8000, 1), (0xA000, 2), (0x9000, 0), (0x9001, 0x40), (0xB003, 0)] {
        write(&mut nes, addr, value);
    }
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [62, 6, 5, 63]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 0x33, 4, 5, 6, 7]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
}

// ---------------------------------------------------------------------- rendering

fn poke(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
}

/// A program that keeps rewriting the CHR banks, the mirroring, the PRG banks and the layout,
/// the pattern tables and the sprite size through $2000, with background and sprites on, so
/// that the writes land anywhere in the lines. It scrolls too, so that the mirroring shows.
fn busy_program() -> Vec<u8> {
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x1E, 0x8D, 0x01, 0x20, // LDA #$1E STA $2001
        0xA2, 0x00, // LDX #$00
    ];
    let main = 0xE010 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0xE8, 0x8A, // INX TXA
        0x8D, 0x00, 0xB0, 0x49, 0x05, // STA $B000 EOR #$05
        0x8D, 0x05, 0xB0, 0x49, 0x0B, // STA $B005 EOR #$0B
        0x8D, 0x03, 0xB0, 0x49, 0x16, // STA $B003 EOR #$16
        0x8D, 0x06, 0xB0, 0x0A, // STA $B006 ASL A
        0x8D, 0x01, 0x90, 0x8A, // STA $9001 TXA
        0x8D, 0x00, 0x80, 0x0A, // STA $8000 ASL A
        0x8D, 0x00, 0x90, 0x8A, // STA $9000 TXA
        0x8D, 0x00, 0xA0, // STA $A000
        0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // STA $2005 STA $2005
        0x29, 0x3B, 0x8D, 0x00, 0x20, // AND #$3B STA $2000
        0xA0, 0x1D, 0x88, 0xD0, 0xFD, // LDY #$1D: DEY BNE
    ]);
    let [lo, hi] = main.to_le_bytes();
    code.extend([0x4C, lo, hi]);
    code
}

#[test]
fn register_writes_render_like_dot_by_dot() {
    let mut prg = idle_prg(16);
    let code = busy_program();
    let last = prg.len() - 0x2000;
    prg[last + 0x10..][..code.len()].copy_from_slice(&code);
    prg[last + 0x0F] = 0x40; // RTI
    prg[last + 0x1FFA..].copy_from_slice(&[0x0F, 0xE0, 0x10, 0xE0, 0x0F, 0xE0]);
    let cart = cart(PLAIN, &prg);
    let make = || {
        let mut nes = Nes::new(&cart).unwrap();
        for i in 0..0x1000u16 {
            poke(&mut nes, 0x2000 + i, (i * 7 + i / 32 * 3) as u8);
        }
        for i in 0..32u16 {
            poke(&mut nes, 0x3F00 + i, (i * 5) as u8 & 0x3F);
        }
        for n in 0..64u8 {
            let sprite = [n.wrapping_mul(4), n.wrapping_mul(13), n & 0xC3, n.wrapping_mul(37)];
            for (k, v) in sprite.into_iter().enumerate() {
                nes.bus.ppu.poke_oam(n * 4 + k as u8, v);
            }
        }
        nes
    };
    let (mut fast, mut dots, mut lockstep) = (make(), make(), make());
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switched banks or the mirroring without catching
    // the PPU up first would show here.
    lockstep.bus.set_ppu_lockstep(true);
    for frame in 0..8 {
        fast.run_frame();
        dots.run_frame();
        lockstep.run_frame();
        assert!(fast.frame_buffer() == dots.frame_buffer(), "frame {frame}: pixels (dots)");
        assert!(fast.frame_buffer() == lockstep.frame_buffer(), "frame {frame}: pixels (lockstep)");
        assert!(fast.save_state() == dots.save_state(), "frame {frame}: state differs");
    }
    assert!(board(&fast).state().chr_banks != [0, 1, 2, 3, 4, 5, 6, 7], "the loop ran");
}
