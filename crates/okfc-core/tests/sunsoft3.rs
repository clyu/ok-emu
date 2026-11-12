//! Mapper 67 (Sunsoft-3): the register decoding, PRG and CHR banking, the mirroring, PRG-RAM,
//! header checks, the CPU-cycle IRQ counter (its exact timing, the stop when it wraps, the
//! $C800 toggle, the acknowledgement, and the lazy counting against a counter clocked in every
//! cycle), register writes while the PPU renders, in batches like dot by dot, and save states,
//! using synthetic cartridges.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::sunsoft3::Sunsoft3;
use okfc_core::mapper::{Mapper, MapperSnapshot};

/// 16 KiB PRG-ROM banks of the test board (256 KiB, as many as the register reaches).
const PRG_BANKS: usize = 16;
/// 1 KiB CHR-ROM pages (128 KiB, as many as the registers reach).
const CHR_PAGES: usize = 128;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    /// PRG-RAM in bytes (battery-backed if `battery`).
    prg_ram: usize,
    battery: bool,
    /// 8 KiB of CHR-RAM instead of CHR-ROM.
    chr_ram: bool,
}

/// Like the games: no PRG-RAM, CHR-ROM.
const PLAIN: Header = Header { prg_ram: 0, battery: false, chr_ram: false };
/// 8 KiB of battery-backed PRG-RAM, which no Sunsoft-3 game has, but headers can ask for.
const BATTERY: Header = Header { prg_ram: 0x2000, battery: true, chr_ram: false };

/// NES 2.0 mapper 67 image with horizontal mirroring in the header, like the games: 16 KiB
/// PRG banks starting with their bank number, 1 KiB CHR pages with their number in the first
/// byte and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { CHR_PAGES / 8 };
    let shift = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let (ram, nvram) = if h.battery { (0, shift(h.prg_ram)) } else { (shift(h.prg_ram), 0) };
    let flags6 = 0x30 | u8::from(h.battery) << 1;
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom as u8, flags6, 0x48];
    img.extend_from_slice(&[0, 0, nvram << 4 | ram, if h.chr_ram { 0x07 } else { 0 }, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    if !h.chr_ram {
        for page in 0..CHR_PAGES {
            img.push(page as u8);
            img.extend((1..0x400u32).map(|i| (i.wrapping_mul(29) ^ (i >> 4) ^ (page as u32 * 13)) as u8));
        }
    }
    img
}

/// PRG with bank markers and vectors pointing at an endless loop at $C001.
fn idle_prg(banks: usize) -> Vec<u8> {
    let mut prg = vec![0xEA; banks * 0x4000];
    for b in 0..banks {
        prg[b * 0x4000] = b as u8;
    }
    let last = (banks - 1) * 0x4000;
    prg[last + 1..last + 4].copy_from_slice(&[0x4C, 0x01, 0xC0]); // $C001: JMP $C001
    prg[last + 0x3FFA..].copy_from_slice(&[0x01, 0xC0, 0x01, 0xC0, 0x01, 0xC0]);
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

fn board(nes: &Nes) -> &Sunsoft3 {
    match &nes.bus.mapper {
        Mapper::Sunsoft3(m) => m,
        _ => panic!("not a Sunsoft-3 board"),
    }
}

/// Bank markers at $8000 and $C000.
fn prg_windows(nes: &Nes) -> [u8; 2] {
    [nes.bus.peek(0x8000), nes.bus.peek(0xC000)]
}

/// CHR page visible in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|i| nes.bus.ppu.peek_vram(&nes.bus.mapper, i as u16 * 0x400))
}

/// The 1 KiB pages that 2 KiB banks `banks` show.
fn pages(banks: [u8; 4]) -> [u8; 8] {
    std::array::from_fn(|i| banks[i / 2] * 2 + (i & 1) as u8)
}

/// Read `addr` with `open_bus` left on the data bus.
fn read_with_bus(nes: &mut Nes, addr: u16, open_bus: u8) -> u8 {
    nes.bus.open_bus = open_bus;
    nes.bus.read_access(addr)
}

// ---------------------------------------------------------------------- banking

#[test]
fn power_on_state() {
    let mut nes = console(PLAIN);
    assert_eq!(prg_windows(&nes), [0, 15]);
    assert_eq!(chr_windows(&nes), pages([0; 4]));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical, "the register's 0, not the header's");
    assert!(!board(&nes).state().irq_enabled);
    // So does the power button.
    write(&mut nes, 0xF800, 9);
    write(&mut nes, 0x9800, 7);
    write(&mut nes, 0xE800, 1);
    write(&mut nes, 0xC800, 0x12);
    write(&mut nes, 0xD800, 0x10);
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 15]);
    assert_eq!(chr_windows(&nes), pages([0; 4]));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    assert_eq!(board(&nes).state().irq_counter, 0);
    assert!(!board(&nes).state().irq_enabled && !board(&nes).state().irq_low_next);
}

#[test]
fn prg_register_switches_8000() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0xF800, 0x05);
    assert_eq!(prg_windows(&nes), [5, 15]);
    // Bits 0-3; the register fills $F800-$FFFF.
    write(&mut nes, 0xFFFF, 0xFA);
    assert_eq!(prg_windows(&nes), [10, 15]);
    assert_eq!(board(&nes).state().prg_bank, 0x0A);
    write(&mut nes, 0xFC00, 0x13);
    assert_eq!(prg_windows(&nes), [3, 15]);
    // $F000-$F7FF (A11 clear) is the IRQ acknowledgement, not the PRG register.
    write(&mut nes, 0xF000, 0x07);
    write(&mut nes, 0xF7FF, 0x07);
    assert_eq!(prg_windows(&nes), [3, 15]);
    // Bank numbers wrap at the size of the image: 128 KiB, like the games.
    let mut nes = Nes::new(&cart(PLAIN, &idle_prg(8))).unwrap();
    assert_eq!(prg_windows(&nes), [0, 7]);
    write(&mut nes, 0xF800, 0x0E);
    assert_eq!(prg_windows(&nes), [6, 7]);
}

#[test]
fn chr_banks_take_six_bits() {
    let mut nes = console(PLAIN);
    let banks = [0x3F, 0x00, 0x2A, 0x15];
    for (w, &b) in banks.iter().enumerate() {
        write(&mut nes, 0x8800 + w as u16 * 0x1000, b);
    }
    assert_eq!(chr_windows(&nes), pages(banks));
    assert_eq!(board(&nes).state().chr_banks, banks);
    // Bits 6-7 are ignored, and each register fills its 2 KiB.
    write(&mut nes, 0x8FFF, 0xC1);
    write(&mut nes, 0xBC00, 0x42);
    assert_eq!(chr_windows(&nes), pages([1, 0, 0x2A, 2]));
    // A11 clear decodes none of them.
    for addr in [0x8000, 0x87FF, 0x9000, 0xA000, 0xB7FF] {
        write(&mut nes, addr, 0x33);
    }
    assert_eq!(chr_windows(&nes), pages([1, 0, 0x2A, 2]));
    assert_eq!(prg_windows(&nes), [0, 15]);
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = console(Header { chr_ram: true, ..PLAIN });
    for w in 0..4u16 {
        write(&mut nes, 0x8800 + w * 0x1000, 3 - w as u8);
    }
    // 8 KiB: the bank numbers wrap at 4.
    write(&mut nes, 0xB800, 0x3C);
    for w in 0..4u16 {
        nes.bus.mapper.ppu_write(w * 0x800 + 1, 0xA0 + w as u8);
    }
    let bank = |n: usize| nes.bus.mapper.chr_peek(n * 0x800 + 1);
    assert_eq!([bank(3), bank(2), bank(1), bank(0)], [0xA0, 0xA1, 0xA2, 0xA3]);
}

#[test]
fn mirroring() {
    let mut nes = console(PLAIN);
    // Bits 0-1; the others do nothing, and the register fills $E800-$EFFF.
    let expected = [
        (0xE800, 0x00, Mirroring::Vertical),
        (0xE800, 0x01, Mirroring::Horizontal),
        (0xEFFF, 0x02, Mirroring::SingleScreenLow),
        (0xEB00, 0x03, Mirroring::SingleScreenHigh),
        (0xEF00, 0xFD, Mirroring::Horizontal),
        (0xE800, 0xFC, Mirroring::Vertical),
    ];
    for (addr, v, m) in expected {
        write(&mut nes, addr, v);
        assert_eq!(nes.bus.mapper.mirroring(), m, "{addr:04X} {v:02X}");
    }
    write(&mut nes, 0xE000, 0x01);
    write(&mut nes, 0xE7FF, 0x01);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical, "A11 clear");
    // Writes to $2000 land in CIRAM where the mirroring says.
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2805), 0x77, "vertical");
    write(&mut nes, 0xE800, 0x02);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2C05), 0x77, "one screen, page 0");
    write(&mut nes, 0xE800, 0x03);
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2006, 0x55);
    write(&mut nes, 0xE800, 0x00);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2406), 0x55, "one screen, page 1");
    assert_ne!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2006), 0x55);
}

#[test]
fn unsupported_headers_are_rejected() {
    let make = |prg: &[u8], h: Header| Nes::new(&cart(h, prg));
    // A power of two from 16 to 256 KiB of PRG-ROM.
    assert!(make(&idle_prg(32), PLAIN).is_err());
    assert!(make(&idle_prg(3), PLAIN).is_err());
    assert!(make(&idle_prg(1), PLAIN).is_ok());
    // At most 8 KiB of PRG-RAM.
    assert!(make(&idle_prg(8), Header { prg_ram: 0x8000, ..PLAIN }).is_err());
    assert!(make(&idle_prg(8), BATTERY).is_ok());
    // At most 128 KiB of CHR-ROM.
    let mut img = image(PLAIN, &idle_prg(8));
    img[5] = 32;
    img.extend(std::iter::repeat_n(0, 0x20000));
    assert!(Nes::new(&Cartridge::from_bytes(&img).unwrap()).is_err());
}

// ---------------------------------------------------------------------- $6000-$7FFF

#[test]
fn prg_ram_is_always_enabled() {
    let mut nes = console(BATTERY);
    write(&mut nes, 0x6000, 0x5A);
    write(&mut nes, 0x7FFF, 0xA5);
    for addr in [0x8000, 0x8800, 0xC800, 0xD800, 0xE800, 0xF800] {
        write(&mut nes, addr, 0);
    }
    assert_eq!([nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)], [0x5A, 0xA5]);
    assert_eq!(nes.battery_ram()[0x1FFF], 0xA5);
}

#[test]
fn missing_ram_is_open_bus() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x6000, 0x3C);
    write(&mut nes, 0x7800, 0x3C);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x61), 0x61);
    assert_eq!(prg_windows(&nes), [0, 15], "the writes reached no register");
    assert_eq!(chr_windows(&nes), pages([0; 4]));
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

/// Write `value` to the counter, high byte first.
fn set_counter(nes: &mut Nes, value: u16) {
    write(nes, 0xC800, (value >> 8) as u8);
    write(nes, 0xC800, value as u8);
}

/// Stop the counter, load `value` and start it, as Fantasy Zone II does.
fn start(nes: &mut Nes, value: u16) {
    write(nes, 0xD800, 0);
    set_counter(nes, value);
    write(nes, 0xD800, 0x10);
}

#[test]
fn counter_raises_the_irq_when_it_wraps() {
    for value in [0u16, 1, 2, 0x100, 0x1234, 0xFFFF] {
        let mut nes = console(PLAIN);
        // The write cycle's clock comes before the enable; the next one sees the counter at
        // `value`, and the `value + 1`th wraps it from 0 to $FFFF. The CPU sees the IRQ at the
        // end of that cycle.
        start(&mut nes, value);
        assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(u64::from(value) + 2), "counter {value:04X}");
        // It stops at $FFFF and clears its enable.
        run_cycles(&mut nes, 1000);
        assert_eq!(counter(&nes), 0xFFFF, "counter {value:04X}");
        assert!(!board(&nes).state().irq_enabled);
        assert!(nes.bus.mapper.irq_line());
        assert_eq!(nes.bus.mapper.cpu_irq_cycle(), None);
    }
}

#[test]
fn only_writes_with_a11_clear_acknowledge() {
    let mut nes = console(PLAIN);
    start(&mut nes, 0x10);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(0x12));
    // Neither the counter nor its enable, nor any other register, acknowledges it.
    for addr in [0x8800, 0x9800, 0xA800, 0xB800, 0xC800, 0xC800, 0xD800, 0xE800, 0xF800, 0x6000] {
        write(&mut nes, addr, 0);
    }
    assert!(nes.bus.mapper.irq_line());
    // Enabled again, the counter runs from what was written (0) and wraps again; the IRQ
    // stays asserted.
    write(&mut nes, 0xD800, 0x10);
    assert_eq!(counter(&nes), 0);
    run_cycles(&mut nes, 2);
    assert_eq!(counter(&nes), 0xFFFF);
    assert!(!board(&nes).state().irq_enabled);
    assert!(nes.bus.mapper.irq_line());
    // Any write to $8000-$FFFF with A11 clear acknowledges it, and leaves the counter alone.
    write(&mut nes, 0x8000, 0);
    assert!(!nes.bus.mapper.irq_line());
    for addr in [0x87FF, 0x9234, 0xC000, 0xD7FF, 0xF000, 0xF7FF] {
        start(&mut nes, 3);
        assert_eq!(cycles_until_irq(&mut nes, 100), Some(5), "{addr:04X}");
        write(&mut nes, addr, 0xFF);
        assert!(!nes.bus.mapper.irq_line(), "{addr:04X}");
        assert_eq!(counter(&nes), 0xFFFF);
    }
    // An acknowledgement leaves a running counter running; the write's cycle counted.
    start(&mut nes, 50);
    run_cycles(&mut nes, 10);
    write(&mut nes, 0x8000, 0);
    assert_eq!(counter(&nes), 40);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(42));
}

#[test]
fn c800_writes_the_counter_high_byte_first() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0xC800, 0x12);
    assert_eq!(counter(&nes), 0x1200);
    assert!(board(&nes).state().irq_low_next);
    write(&mut nes, 0xCFFF, 0x34);
    assert_eq!(counter(&nes), 0x1234);
    // A third write is a first one again.
    write(&mut nes, 0xCC00, 0x56);
    assert_eq!(counter(&nes), 0x5634);
    // A $D800 write, whatever its value, makes the next one the first.
    write(&mut nes, 0xD800, 0x00);
    write(&mut nes, 0xC800, 0x78);
    assert_eq!(counter(&nes), 0x7834);
    write(&mut nes, 0xDFFF, 0xEF);
    assert!(!board(&nes).state().irq_enabled, "bit 4 clear");
    write(&mut nes, 0xC800, 0x9A);
    write(&mut nes, 0xC800, 0xBC);
    assert_eq!(counter(&nes), 0x9ABC);
    // Writes with A11 clear are not $C800.
    write(&mut nes, 0xC000, 0x11);
    write(&mut nes, 0xC7FF, 0x22);
    assert_eq!(counter(&nes), 0x9ABC);
    assert!(!board(&nes).state().irq_low_next);
}

#[test]
fn c800_writes_the_live_counter() {
    let mut nes = console(PLAIN);
    start(&mut nes, 0x0280);
    run_cycles(&mut nes, 0x41);
    assert_eq!(counter(&nes), 0x0240);
    // The high byte replaced after the write cycle's clock: $023F becomes $053F.
    write(&mut nes, 0xC800, 0x05);
    assert_eq!(counter(&nes), 0x053F);
    // The counter goes on counting, and borrows from the new high byte.
    run_cycles(&mut nes, 0x41);
    assert_eq!(counter(&nes), 0x04FF);
    write(&mut nes, 0xC800, 0x10);
    assert_eq!(counter(&nes), 0x0410);
    assert_eq!(cycles_until_irq(&mut nes, 0x1000), Some(0x412));
}

#[test]
fn counter_holds_while_disabled() {
    let mut nes = console(PLAIN);
    // Loaded while disabled, it does not count.
    set_counter(&mut nes, 500);
    assert_eq!(cycles_until_irq(&mut nes, 2000), None);
    assert_eq!(counter(&nes), 500);
    write(&mut nes, 0xD800, 0x10);
    run_cycles(&mut nes, 11);
    // Disabled again: the write cycle counted.
    write(&mut nes, 0xD800, 0xEF);
    assert_eq!(counter(&nes), 489);
    assert_eq!(cycles_until_irq(&mut nes, 2000), None);
    assert_eq!(counter(&nes), 489);
    // Enabled again, it goes on from there.
    write(&mut nes, 0xD800, 0xFF);
    assert_eq!(cycles_until_irq(&mut nes, 2000), Some(491));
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
const ORA_IMM: u8 = 0x09;
const ASL: u8 = 0x0A;
const INC_ZP: u8 = 0xE6;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler writes a short count into the counter and enables it again (several
    /// IRQs per frame), as Fantasy Zone II does; otherwise the counter stays stopped until the
    /// next NMI starts it.
    pub const REARM: u8 = 0x01;
    /// The IRQ handler switches the background's first CHR bank and the mirroring (the
    /// picture depends on the IRQ timing).
    pub const CHR: u8 = 0x04;
    /// The main loop switches the PRG bank, and reads it and PRG-RAM.
    pub const PRG: u8 = 0x08;
    /// The main loop turns the counter on and off while it runs, which also restarts the
    /// $C800 toggle.
    pub const TOGGLE: u8 = 0x10;
    /// The main loop writes the running counter at $C800, a byte at a time.
    pub const LIVE: u8 = 0x20;
}

/// A program that renders, starts the IRQ counter at `start` in every NMI and counts IRQs at
/// $12 (frames at $11).
fn irq_program(h: Header, start: u16, rearm: u8, flags: u8) -> Cartridge {
    const CFG: u16 = 0xFFF0; // start low, start high, re-arm count, flags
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
    // Different tiles in the two CIRAM pages (vertical mirroring), so that the one-screen modes
    // show.
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0xE800);
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x08, 0xA2, 0x00]); // LDY #8 LDX #0: 8 x 256 bytes
    a.label("nt").op(&[0x8A, 0xC0, 0x05, 0x6A]).abs(STA_ABS, 0x2007); // TXA CPY #5 ROR A
    a.op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt"); // INX, DEY
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000); // NMI on, sprites at $1000
    a.op(&[LDA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI
    a.label("main").op(&[INC_ZP, 0x10]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PRG]).branch(BEQ, "no_prg");
    // The loop count picks the bank.
    a.op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0xF800);
    a.abs(LDA_ABS, 0x8000).abs(STA_ABS, 0x0300);
    a.abs(LDA_ABS, 0x6123).abs(STA_ABS, 0x0302).op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0x6123);
    a.label("no_prg").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::LIVE]).branch(BEQ, "no_live");
    a.op(&[LDA_ZP, 0x10, AND_IMM, 0x07]).abs(STA_ABS, 0xC800);
    a.label("no_live").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::TOGGLE]).branch(BEQ, "main");
    // Bit 4 from bit 0 of the loop count.
    a.op(&[LDA_ZP, 0x10, ASL, ASL, ASL, ASL]).abs(STA_ABS, 0xD800);
    a.jump("main");

    a.label("nmi").op(&[0x48, INC_ZP, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0xD800); // stop, first byte next
    a.abs(STA_ABS, 0x8800).abs(STA_ABS, 0xE800); // CHR bank 0, vertical
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0xC800).abs(LDA_ABS, CFG).abs(STA_ABS, 0xC800);
    a.op(&[LDA_IMM, 0x10]).abs(STA_ABS, 0xD800); // start
    a.op(&[0x68, 0x40]); // PLA RTI

    a.label("irq").op(&[0x48, INC_ZP, 0x12]);
    a.abs(STA_ABS, 0x8000); // acknowledge
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::REARM]).branch(BEQ, "irq_chr");
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0xD800); // first byte next, whatever the main loop did
    a.abs(STA_ABS, 0xC800).abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0xC800);
    a.op(&[LDA_IMM, 0x10]).abs(STA_ABS, 0xD800);
    a.label("irq_chr").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::CHR]).branch(BEQ, "done");
    a.op(&[LDA_ZP, 0x12, ORA_IMM, 0x20]).abs(STA_ABS, 0x8800);
    a.op(&[LDA_ZP, 0x12]).abs(STA_ABS, 0xE800);
    a.label("done").op(&[0x68, 0x40]); // PLA RTI
    let (code, labels) = a.finish();

    let mut prg = idle_prg(PRG_BANKS);
    let top = PRG_BANKS * 0x4000 - 0x2000; // $E000
    prg[top..top + code.len()].copy_from_slice(&code);
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8, (i * 13) as u8];
        prg[top + 0x1E00 + i * 4..][..4].copy_from_slice(&s);
    }
    prg[top + 0x1FF0..][..4].copy_from_slice(&[start as u8, (start >> 8) as u8, rearm, flags]);
    let vectors = [labels["nmi"], labels["reset"], labels["irq"]];
    for (i, v) in vectors.iter().enumerate() {
        prg[top + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    cart(h, &prg)
}

/// The board state with the counter as of now: the cycle up to which it was last clocked
/// depends on how often it was brought up to date, which the program cannot see.
fn board_view(nes: &Nes) -> String {
    let MapperSnapshot::Sunsoft3 { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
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
        ("IRQ storm", PLAIN, 0, 0, REARM | CHR),
        ("toggled", PLAIN, 3000, 255, REARM | CHR | TOGGLE),
        ("toggled, once per frame", BATTERY, 700, 0, CHR | PRG | TOGGLE),
        ("live writes", PLAIN, 1500, 90, REARM | CHR | LIVE),
        ("live writes, toggled", BATTERY, 900, 40, REARM | CHR | PRG | LIVE | TOGGLE),
    ];
    for &(what, h, start, rearm, flags) in variants {
        let irqs = compare_with_lockstep(&irq_program(h, start, rearm, flags), 8, what);
        assert!(irqs > 0, "{what}: no IRQs");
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
    let cart = irq_program(BATTERY, 2500, 120, flag::REARM | flag::CHR | flag::PRG | flag::LIVE);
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
    for (addr, value) in [(0xF800, 5), (0xE800, 3), (0xA800, 0x33), (0xC800, 0x44)] {
        write(&mut nes, addr, value);
    }
    let state = nes.save_state();
    for (addr, value) in [(0xF800, 1), (0xE800, 0), (0xA800, 0), (0xD800, 0), (0xC800, 0x55)] {
        write(&mut nes, addr, value);
    }
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [5, 15]);
    assert_eq!(chr_windows(&nes), pages([0, 0, 0x33, 0]));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh);
    // The toggle too: the next write is the low byte.
    write(&mut nes, 0xC800, 0x66);
    assert_eq!(counter(&nes), 0x4466);
}

// ---------------------------------------------------------------------- rendering

fn poke(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
}

/// A program that keeps rewriting the CHR banks, the mirroring and the PRG bank, the pattern
/// tables and the sprite size through $2000, with background and sprites on, so that the
/// writes land anywhere in the lines. It scrolls too, so that the mirroring shows.
fn busy_program() -> Vec<u8> {
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x1E, 0x8D, 0x01, 0x20, // LDA #$1E STA $2001
        0xA2, 0x00, // LDX #$00
    ];
    let main = 0xC010 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0xE8, 0x8A, // INX TXA
        0x8D, 0x00, 0x88, 0x49, 0x05, // STA $8800 EOR #$05
        0x8D, 0x00, 0xA8, 0x49, 0x0B, // STA $A800 EOR #$0B
        0x8D, 0xFF, 0x9F, 0x49, 0x16, // STA $9FFF EOR #$16
        0x8D, 0x00, 0xB8, 0x4A, // STA $B800 LSR A
        0x8D, 0x00, 0xE8, 0x8A, // STA $E800 TXA
        0x8D, 0x00, 0xF8, // STA $F800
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
    let mut prg = idle_prg(8);
    let code = busy_program();
    let last = prg.len() - 0x4000;
    prg[last + 0x10..][..code.len()].copy_from_slice(&code);
    prg[last + 0x0F] = 0x40; // RTI
    prg[last + 0x3FFA..].copy_from_slice(&[0x0F, 0xC0, 0x10, 0xC0, 0x0F, 0xC0]);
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
    assert!(board(&fast).state().chr_banks != [0; 4], "the loop ran");
}
