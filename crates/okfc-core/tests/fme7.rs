//! Mapper 69 (Sunsoft FME-7, 5A, 5B): the command and parameter registers, PRG banking (six
//! bank bits), what $6000-$7FFF shows (a ROM bank, PRG-RAM, or open bus while the RAM is
//! disabled), CHR banking, mirroring, the CPU-cycle IRQ counter (its exact timing, the
//! separate counting and IRQ enables, and the lazy counting against a counter clocked in every
//! cycle), the 5B's audio as the speaker hears it, battery RAM and save states.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::fme7::{Fme7, LowWindow};
use okfc_core::mapper::{Mapper, MapperSnapshot};

/// 8 KiB PRG-ROM banks of the test board (512 KiB, as many as the FME-7 reaches).
const PRG_BANKS: usize = 64;
/// 1 KiB CHR-ROM banks (256 KiB, as many as the registers reach).
const CHR_BANKS: usize = 256;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    /// PRG-RAM in bytes (battery-backed if `battery`).
    prg_ram: usize,
    battery: bool,
    /// 8 KiB of CHR-RAM instead of CHR-ROM.
    chr_ram: bool,
}

/// Like Batman and Gimmick!: no PRG-RAM.
const PLAIN: Header = Header { prg_ram: 0, battery: false, chr_ram: false };
/// Like Honoo no Toukyuuji - Dodge Danpei 2: 8 KiB of battery-backed PRG-RAM.
const BATTERY: Header = Header { prg_ram: 0x2000, battery: true, chr_ram: false };

/// NES 2.0 mapper 69 image with horizontal mirroring: 8 KiB PRG banks starting with their bank
/// number, 1 KiB CHR banks with their number in the first byte and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { CHR_BANKS / 8 };
    let shift = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let (ram, nvram) = if h.battery { (0, shift(h.prg_ram)) } else { (shift(h.prg_ram), 0) };
    let flags6 = 0x50 | u8::from(h.battery) << 1;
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

fn console(h: Header) -> Nes {
    Nes::new(&Cartridge::from_bytes(&image(h, &idle_prg(PRG_BANKS))).unwrap()).unwrap()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

/// Run command `c` with `value`: select it at $8000, write the value to $A000.
fn command(nes: &mut Nes, c: u8, value: u8) {
    write(nes, 0x8000, c);
    write(nes, 0xA000, value);
}

fn board(nes: &Nes) -> &Fme7 {
    match &nes.bus.mapper {
        Mapper::Fme7(m) => m,
        _ => panic!("not an FME-7 board"),
    }
}

/// Bank markers at $6000, $8000, $A000, $C000 and $E000.
fn prg_windows(nes: &Nes) -> [u8; 5] {
    [0x6000, 0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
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
fn prg_banks_take_six_bits() {
    let mut nes = console(PLAIN);
    assert_eq!(prg_windows(&nes), [0, 0, 1, 2, 63], "power-on");
    command(&mut nes, 9, 0x05);
    command(&mut nes, 0xA, 0x2A);
    command(&mut nes, 0xB, 0x3F);
    assert_eq!(prg_windows(&nes), [0, 5, 42, 63, 63]);
    // Bits 6 and 7 are not bank bits.
    command(&mut nes, 9, 0xC7);
    assert_eq!(prg_windows(&nes), [0, 7, 42, 63, 63]);
    // Command 8 puts a ROM bank at $6000 (bit 6 clear, whatever bit 7 says).
    command(&mut nes, 8, 0x21);
    assert_eq!(prg_windows(&nes)[0], 33);
    command(&mut nes, 8, 0x83);
    assert_eq!(prg_windows(&nes)[0], 3);
    assert_eq!(board(&nes).low_window(), LowWindow::Rom(3));
    // Smaller ROMs wrap the bank numbers and fix their own last bank.
    let prg = idle_prg(16);
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(PLAIN, &prg)).unwrap()).unwrap();
    command(&mut nes, 9, 0x13);
    command(&mut nes, 8, 0x3E);
    assert_eq!(prg_windows(&nes), [14, 3, 1, 2, 15]);
}

#[test]
fn commands_are_selected_at_8000_and_run_at_a000() {
    let mut nes = console(PLAIN);
    // Each register covers its whole 8 KiB; $8000 keeps bits 0-3.
    write(&mut nes, 0x9FFF, 0xF9);
    write(&mut nes, 0xBFFF, 4);
    // The command stays selected for further parameter writes.
    write(&mut nes, 0xA123, 6);
    assert_eq!(prg_windows(&nes)[1], 6);
    assert_eq!(board(&nes).state().command, 9);
    // $C000-$FFFF (the 5B's audio registers) and ROM or disabled RAM at $6000 run nothing.
    for addr in [0xC000, 0xDFFF, 0xE000, 0xFFFF, 0x6000, 0x7FFF] {
        write(&mut nes, addr, 0x0B);
    }
    assert_eq!(prg_windows(&nes), [0, 6, 1, 2, 63]);
    assert_eq!(board(&nes).state().command, 9);
}

#[test]
fn chr_banks_take_eight_bits() {
    let mut nes = console(PLAIN);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on");
    let banks = [0x00, 0xFF, 0x80, 0x7F, 0x11, 0xA5, 0x5A, 0xC3];
    for (w, &b) in banks.iter().enumerate() {
        command(&mut nes, w as u8, b);
    }
    assert_eq!(chr_windows(&nes), banks);
    assert_eq!(board(&nes).state().chr_banks, banks);
}

#[test]
fn chr_ram_is_banked_too() {
    let h = Header { chr_ram: true, ..PLAIN };
    let mut nes = console(h);
    for w in 0..8u8 {
        command(&mut nes, w, 7 - w);
    }
    // 8 KiB: the bank numbers wrap at 8.
    command(&mut nes, 7, 0xF8);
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
    let expected =
        [Mirroring::Vertical, Mirroring::Horizontal, Mirroring::SingleScreenLow, Mirroring::SingleScreenHigh];
    for (v, m) in expected.into_iter().enumerate() {
        command(&mut nes, 0xC, 0xFC | v as u8);
        assert_eq!(nes.bus.mapper.mirroring(), m);
    }
    // Writes to $2000 land in CIRAM where the mirroring says.
    command(&mut nes, 0xC, 1);
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2405), 0x77, "horizontal");
}

#[test]
fn unsupported_headers_are_rejected() {
    let cart = |prg: &[u8], h: Header| Cartridge::from_bytes(&image(h, prg)).unwrap();
    // Up to 512 KiB of PRG-ROM, a power of two.
    assert!(Nes::new(&cart(&idle_prg(128), PLAIN)).is_err());
    assert!(Nes::new(&cart(&idle_prg(6), PLAIN)).is_err());
    // At most 8 KiB of PRG-RAM, as on Sunsoft's boards.
    assert!(Nes::new(&cart(&idle_prg(16), Header { prg_ram: 0x8000, ..PLAIN })).is_err());
    assert!(Nes::new(&cart(&idle_prg(16), BATTERY)).is_ok());
}

// ---------------------------------------------------------------------- $6000-$7FFF

#[test]
fn prg_ram_is_selected_and_enabled_by_command_8() {
    let mut nes = console(BATTERY);
    // Power-on: ROM bank 0; writes do not reach the RAM.
    write(&mut nes, 0x6000, 0x5A);
    assert_eq!(nes.bus.read_access(0x6000), 0);
    // RAM, enabled.
    command(&mut nes, 8, 0xC0);
    assert_eq!(board(&nes).low_window(), LowWindow::Ram);
    write(&mut nes, 0x6000, 0x5A);
    write(&mut nes, 0x7FFF, 0xA5);
    assert_eq!([nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)], [0x5A, 0xA5]);
    assert_eq!(nes.battery_ram()[0x1FFF], 0xA5);
    // RAM, disabled: open bus, writes ignored, the contents kept.
    command(&mut nes, 8, 0x40);
    assert_eq!(board(&nes).low_window(), LowWindow::Disabled);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x60), 0x60);
    write(&mut nes, 0x6000, 0x11);
    assert_eq!(nes.bus.peek(0x6000), 0x5A, "debugger peeks still see the RAM");
    // The bank bits do not reach the 8 KiB RAM.
    command(&mut nes, 8, 0xFF);
    assert_eq!(nes.bus.read_access(0x6000), 0x5A);
    // And back to ROM, which ignores writes.
    command(&mut nes, 8, 0x05);
    write(&mut nes, 0x6000, 0x22);
    assert_eq!(nes.bus.read_access(0x6000), 5);
    command(&mut nes, 8, 0xC0);
    assert_eq!(nes.bus.read_access(0x6000), 0x5A);
}

#[test]
fn smaller_ram_is_mirrored_and_missing_ram_is_open_bus() {
    let mut nes = console(Header { prg_ram: 0x800, ..PLAIN });
    command(&mut nes, 8, 0xC0);
    write(&mut nes, 0x6001, 0x3C);
    assert_eq!([0x6801, 0x7001, 0x7801].map(|a| nes.bus.read_access(a)), [0x3C; 3]);
    let mut nes = console(PLAIN);
    command(&mut nes, 8, 0xC0);
    write(&mut nes, 0x6000, 0x3C);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x61), 0x61);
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

fn counter(nes: &Nes) -> u16 {
    board(nes).irq_counter_at(nes.cycles())
}

fn set_counter(nes: &mut Nes, value: u16) {
    command(nes, 0xE, value as u8);
    command(nes, 0xF, (value >> 8) as u8);
}

#[test]
fn counter_raises_the_irq_after_counter_plus_one_cycles() {
    for value in [0u16, 1, 2, 100, 0x1234, 0xFFFF] {
        let mut nes = console(PLAIN);
        nes.bus.end_cycle();
        set_counter(&mut nes, value);
        assert_eq!(cycles_until_irq(&mut nes, 1000), None, "the counter alone does nothing");
        // The write cycle's clock comes before the write; the next one sees the counter at
        // `value`, and the (value + 1)th decrements it from 0. The CPU sees the IRQ at the end
        // of it.
        command(&mut nes, 0xD, 0x81);
        assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(u64::from(value) + 2), "counter {value}");
    }
}

#[test]
fn counting_and_the_irq_are_enabled_apart() {
    let mut nes = console(PLAIN);
    set_counter(&mut nes, 10);
    // The IRQ enabled alone: the counter holds.
    command(&mut nes, 0xD, 0x01);
    assert_eq!(cycles_until_irq(&mut nes, 5000), None);
    assert_eq!(counter(&nes), 10);
    // Counting alone: the counter wraps without an IRQ, and counts on. It starts in the cycle
    // after the write, so 20 cycles from the write count 19 times.
    command(&mut nes, 0xD, 0x80);
    for _ in 0..20 {
        nes.bus.end_cycle();
    }
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(counter(&nes), 10u16.wrapping_sub(19));
    // Enabling the IRQ after the wrap raises it only at the next one. The write cycle counts
    // once more.
    command(&mut nes, 0xD, 0x81);
    let left = 10u16.wrapping_sub(20);
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(u64::from(left) + 2));
}

#[test]
fn irq_stays_asserted_until_d_is_written() {
    let mut nes = console(PLAIN);
    set_counter(&mut nes, 10);
    command(&mut nes, 0xD, 0x81);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(12));
    // The counter wraps and counts on; the IRQ stays, whatever else is written.
    for _ in 0..70_000 {
        nes.bus.end_cycle();
    }
    set_counter(&mut nes, 500);
    command(&mut nes, 0xC, 0);
    write(&mut nes, 0x8000, 0xD);
    assert!(nes.bus.mapper.irq_line());
    // Any write to $D acknowledges it; with bit 7 clear the counter stops.
    write(&mut nes, 0xA000, 0x01);
    assert!(!nes.bus.mapper.irq_line());
    let held = counter(&nes);
    assert_eq!(cycles_until_irq(&mut nes, 70_000), None);
    assert_eq!(counter(&nes), held, "{held:04X}");
    // There is no reload value: acknowledging with both bits set goes on from where the
    // counter is.
    set_counter(&mut nes, 30);
    command(&mut nes, 0xD, 0x81);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(32));
    write(&mut nes, 0xA000, 0x81); // still command $D
    assert!(!nes.bus.mapper.irq_line());
    // The write cycle counts too, so the next IRQ comes after 65536 more cycles.
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(0x10000));
}

#[test]
fn counter_written_while_counting() {
    let mut nes = console(PLAIN);
    set_counter(&mut nes, 0x1234);
    command(&mut nes, 0xD, 0x81);
    for _ in 0..101 {
        nes.bus.end_cycle();
    }
    assert_eq!(counter(&nes), 0x1234 - 100);
    // Each byte changes the running counter at once: 50 counts from the next cycle.
    command(&mut nes, 0xF, 0);
    command(&mut nes, 0xE, 50);
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(52));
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

    /// Run FME-7 command `c` with the accumulator, remembering it at $13 for the IRQ handler.
    fn command(&mut self, c: u8) -> &mut Self {
        self.op(&[0x48, LDA_IMM, c, STA_ZP, 0x13]).abs(STA_ABS, 0x8000).op(&[0x68]).abs(STA_ABS, 0xA000)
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
const STA_ZP: u8 = 0x85;
const STA_ABS: u8 = 0x8D;
const STA_ABS_X: u8 = 0x9D;
const BIT_ABS: u8 = 0x2C;
const AND_IMM: u8 = 0x29;
const ORA_IMM: u8 = 0x09;
const INC_ZP: u8 = 0xE6;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler sets the counter again to the short reload value (several IRQs per
    /// frame).
    pub const REARM: u8 = 0x01;
    /// The IRQ handler only acknowledges, leaving the counter running from $FFFF.
    pub const RUN_ON: u8 = 0x02;
    /// The IRQ handler switches the background's first CHR bank and the mirroring (the
    /// picture depends on the IRQ timing).
    pub const CHR: u8 = 0x04;
    /// The main loop switches the PRG banks at $8000 and $6000 (ROM, RAM, disabled RAM) and
    /// reads and writes them.
    pub const PRG: u8 = 0x08;
    /// The main loop turns the IRQ enable on and off while the counter runs (which also
    /// acknowledges).
    pub const TOGGLE: u8 = 0x10;
    /// The 5B's channels play, tone, noise and envelope, and the main loop changes a period.
    pub const AUDIO: u8 = 0x20;
}

/// A program that renders, starts the IRQ counter at `start` in every NMI and counts IRQs at
/// $12 (frames at $11). The main loop and the IRQ handler share the command register, so the
/// handler selects again, before it returns, the command that the main loop last selected.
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
    a.op(&[0xA2, 0x00]); // LDX #0: CHR banks 0-7
    a.label("chr").op(&[0x8A]).abs(STA_ABS, 0x8000).abs(STA_ABS, 0xA000).op(&[0xE8, 0xE0, 0x08]).branch(BNE, "chr");
    // A palette of distinct colours, so that the picture shows which tiles were fetched.
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00]);
    a.label("pal").op(&[0x8A]).abs(STA_ABS, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal");
    // Different tiles in the two CIRAM pages (vertical mirroring), so that the single-screen
    // modes show which one is selected.
    a.op(&[LDA_IMM, 0]).command(0xC);
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x08, 0xA2, 0x00]); // LDY #8 LDX #0: 8 x 256 bytes
    a.label("nt").op(&[0x8A, 0xC0, 0x05, 0x6A]).abs(STA_ABS, 0x2007); // TXA CPY #5 ROR A
    a.op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt"); // INX, DEY
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::AUDIO]).branch(BEQ, "no_audio");
    // Tone and noise on A, tone on B at the envelope's level, tone on C at volume 8.
    for (reg, v) in [(7u8, 0x30u8), (0, 0x40), (2, 0x55), (3, 1), (4, 0x99), (6, 3)] {
        a.op(&[LDA_IMM, reg]).abs(STA_ABS, 0xC000).op(&[LDA_IMM, v]).abs(STA_ABS, 0xE000);
    }
    for (reg, v) in [(8u8, 0x0Fu8), (9, 0x10), (0xA, 0x08), (0xB, 0x20), (0xD, 0x0E)] {
        a.op(&[LDA_IMM, reg]).abs(STA_ABS, 0xC000).op(&[LDA_IMM, v]).abs(STA_ABS, 0xE000);
    }
    a.label("no_audio").op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000); // NMI on, sprites at $1000
    a.op(&[LDA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI
    a.label("main").op(&[INC_ZP, 0x10]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PRG]).branch(BEQ, "no_prg");
    a.op(&[LDA_ZP, 0x10, AND_IMM, 7]).command(9);
    a.abs(LDA_ABS, 0x8000).abs(STA_ABS, 0x0300);
    // $6000: bits 6-7 of the loop count select ROM, disabled RAM or RAM.
    a.op(&[LDA_ZP, 0x10, AND_IMM, 0xC3]).command(8);
    a.abs(LDA_ABS, 0x6123).abs(STA_ABS, 0x0301).op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0x6123);
    a.label("no_prg").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::TOGGLE]).branch(BEQ, "no_toggle");
    a.op(&[LDA_ZP, 0x10, AND_IMM, 0x01, ORA_IMM, 0x80]).command(0xD);
    a.label("no_toggle").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::AUDIO]).branch(BEQ, "main");
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0xC000).op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0xE000); // tone A
    a.jump("main");

    a.label("nmi").op(&[0x48, INC_ZP, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000);
    a.op(&[LDA_IMM, 0xD]).abs(STA_ABS, 0x8000).op(&[LDA_IMM, 0]).abs(STA_ABS, 0xA000); // stop
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x8000).abs(STA_ABS, 0xA000); // CHR bank 0
    a.op(&[LDA_IMM, 0xC]).abs(STA_ABS, 0x8000).op(&[LDA_IMM, 0]).abs(STA_ABS, 0xA000); // vertical
    a.op(&[LDA_IMM, 0xE]).abs(STA_ABS, 0x8000).abs(LDA_ABS, CFG).abs(STA_ABS, 0xA000);
    a.op(&[LDA_IMM, 0xF]).abs(STA_ABS, 0x8000).abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0xA000);
    a.op(&[LDA_IMM, 0xD]).abs(STA_ABS, 0x8000).op(&[LDA_IMM, 0x81]).abs(STA_ABS, 0xA000); // start
    a.jump("restore");

    a.label("irq").op(&[0x48, INC_ZP, 0x12]);
    a.op(&[LDA_IMM, 0xD]).abs(STA_ABS, 0x8000);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::RUN_ON]).branch(BEQ, "stop");
    a.op(&[LDA_IMM, 0x81]).abs(STA_ABS, 0xA000).jump("irq_chr");
    a.label("stop").op(&[LDA_IMM, 0]).abs(STA_ABS, 0xA000);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::REARM]).branch(BEQ, "irq_chr");
    a.op(&[LDA_IMM, 0xE]).abs(STA_ABS, 0x8000).abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0xA000);
    a.op(&[LDA_IMM, 0xF]).abs(STA_ABS, 0x8000).op(&[LDA_IMM, 0]).abs(STA_ABS, 0xA000);
    a.op(&[LDA_IMM, 0xD]).abs(STA_ABS, 0x8000).op(&[LDA_IMM, 0x81]).abs(STA_ABS, 0xA000);
    a.label("irq_chr").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::CHR]).branch(BEQ, "restore");
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x8000).op(&[LDA_ZP, 0x12]).abs(STA_ABS, 0xA000);
    a.op(&[LDA_IMM, 0xC]).abs(STA_ABS, 0x8000).op(&[LDA_ZP, 0x12, AND_IMM, 3]).abs(STA_ABS, 0xA000);
    a.label("restore").op(&[LDA_ZP, 0x13]).abs(STA_ABS, 0x8000);
    a.op(&[0x68, 0x40]); // PLA RTI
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
    Cartridge::from_bytes(&image(h, &prg)).unwrap()
}

/// The board state with the counter as of now: the cycle up to which it was last clocked
/// depends on how often it was brought up to date, which the program cannot see.
fn board_view(nes: &Nes) -> String {
    let MapperSnapshot::Fme7 { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
    state.irq_counter = board(nes).irq_counter_at(nes.cycles());
    state.irq_synced = 0;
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
        let ram = |n: &Nes| [n.bus.arena.region_dump(Region::Ram), n.bus.arena.region_dump(Region::PrgRam)];
        assert!(ram(&lazy) == ram(&slow), "{what}: frame {frame}: RAM differs");
        assert_eq!(board_view(&lazy), board_view(&slow), "{what}: frame {frame}: board differs");
        assert!(lazy.frame_buffer() == slow.frame_buffer(), "{what}: frame {frame}: pixels differ");
        assert!(lazy.take_audio() == slow.take_audio(), "{what}: frame {frame}: audio differs");
        irqs |= lazy.bus.peek(0x12) != 0;
    }
    irqs
}

#[test]
fn lazy_counter_matches_one_clocked_every_cycle() {
    use flag::*;
    let variants: &[(&str, Header, u16, u8, u8)] = &[
        ("one IRQ per frame", PLAIN, 6000, 0, CHR | PRG),
        ("re-armed", BATTERY, 2000, 150, REARM | CHR | PRG),
        ("IRQ storm", PLAIN, 0, 0, REARM | CHR),
        ("runs on", BATTERY, 900, 0, RUN_ON | CHR | PRG),
        ("toggled", PLAIN, 3000, 255, REARM | CHR | TOGGLE),
        ("runs on, toggled", BATTERY, 700, 0, RUN_ON | CHR | PRG | TOGGLE),
        ("with audio", BATTERY, 1500, 90, REARM | CHR | PRG | AUDIO),
    ];
    for &(what, h, start, reload, flags) in variants {
        assert!(compare_with_lockstep(&irq_program(h, start, reload, flags), 8, what), "{what}: no IRQs");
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
    let cart = irq_program(BATTERY, 2500, 120, flag::REARM | flag::CHR | flag::PRG | flag::AUDIO);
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
    loaded.take_audio();
    for frame in 0..4 {
        nes.run_frame();
        loaded.run_frame();
        assert!(nes.save_state() == loaded.save_state(), "frame {frame}");
    }
    // The loaded console goes on playing.
    assert!(energy(&loaded.take_audio()) > 1e-4);
}

// ---------------------------------------------------------------------- audio

/// Write `v` to the 5B's internal register `reg`.
fn audio(nes: &mut Nes, reg: u8, v: u8) {
    write(nes, 0xC000, reg);
    write(nes, 0xE000, v);
}

fn energy(samples: &[f32]) -> f32 {
    samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32
}

/// Run `settle` frames to let the console's filters settle, and the samples of the next
/// `frames`.
fn samples_of_next_frames(nes: &mut Nes, settle: usize, frames: usize) -> Vec<f32> {
    for _ in 0..settle {
        nes.run_frame();
    }
    nes.take_audio();
    for _ in 0..frames {
        nes.run_frame();
    }
    nes.take_audio()
}

#[test]
fn channels_are_heard() {
    let mut nes = console(PLAIN);
    assert!(energy(&samples_of_next_frames(&mut nes, 1, 1)) < 1e-9, "silent at power-on");
    // Only tones; each channel in turn at volume 15, then 8.
    audio(&mut nes, 7, 0x38);
    let mut loudness = Vec::new();
    for ch in 0..3u8 {
        audio(&mut nes, 2 * ch, 0xFF);
        for volume in [0x0F, 0x08] {
            audio(&mut nes, 8 + ch, volume);
            loudness.push(energy(&samples_of_next_frames(&mut nes, 3, 1)));
        }
        audio(&mut nes, 8 + ch, 0);
        let rest = energy(&samples_of_next_frames(&mut nes, 30, 1));
        assert!(rest < 1e-7, "channel {ch} silent at volume 0 ({rest})");
    }
    assert!(loudness.iter().all(|&e| e > 1e-5), "{loudness:?}");
    // 7 volume steps of 3 dB: 21 dB, some 126 times the energy.
    for pair in loudness.chunks(2) {
        let db = 10.0 * (pair[0] / pair[1]).log10();
        assert!((db - 21.0).abs() < 1.0, "{loudness:?}");
    }
    // The banking did not notice.
    assert_eq!(prg_windows(&nes), [0, 0, 1, 2, 63]);
    assert_eq!(board(&nes).state().command, 0);
}

#[test]
fn tone_frequency_is_the_cpu_clock_over_32_periods() {
    let mut nes = console(PLAIN);
    audio(&mut nes, 7, 0x3E);
    audio(&mut nes, 8, 0x0F);
    audio(&mut nes, 0, 0x00);
    audio(&mut nes, 1, 0x01); // 256: 1789773 / 8192 = 218.5 Hz
    let samples = samples_of_next_frames(&mut nes, 5, 60);
    // The console's high-pass filters turn the square into spikes at its edges; count the
    // rising ones, with some hysteresis.
    let threshold = 0.3 * samples.iter().fold(0f32, |m, s| m.max(s.abs()));
    let (mut rises, mut low) = (0.0, false);
    for &s in &samples {
        if s < -threshold {
            low = true;
        } else if s > threshold && low {
            rises += 1.0;
            low = false;
        }
    }
    let seconds = samples.len() as f64 / f64::from(okfc_core::system::DEFAULT_SAMPLE_RATE);
    let hz = rises / seconds;
    assert!((hz - 1_789_773.0 / 8192.0).abs() < 2.0, "{hz} Hz");
}

#[test]
fn select_with_high_bits_keeps_writes_from_the_chip() {
    let mut nes = console(PLAIN);
    audio(&mut nes, 7, 0x3E);
    audio(&mut nes, 0, 0x80);
    audio(&mut nes, 0x18, 0x0F); // like $08 = 15, but bit 4 of the select is set
    assert!(energy(&samples_of_next_frames(&mut nes, 1, 2)) < 1e-9);
    // The selection stays for further writes.
    audio(&mut nes, 0x08, 0x0F);
    write(&mut nes, 0xFFFF, 0x0E);
    assert_eq!(board(&nes).state().audio.regs[8], 0x0E);
    assert!(energy(&samples_of_next_frames(&mut nes, 1, 2)) > 1e-4);
}
