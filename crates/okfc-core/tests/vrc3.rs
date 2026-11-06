//! Mapper 73 (Konami VRC3): PRG banking (three bank bits), PRG-RAM, the unbanked CHR-RAM and
//! soldered mirroring, the IRQ latch, the 16-bit counter and its 8-bit mode (exact timing,
//! reloads, the acknowledgement that copies A into E, and the lazy counting against a counter
//! clocked in every cycle), and save states.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::vrc3::Vrc3;
use okfc_core::mapper::{Mapper, MapperSnapshot};

/// 16 KiB PRG-ROM banks of the test board (128 KiB, as many as the VRC3 reaches).
const PRG_BANKS: usize = 8;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    /// PRG-RAM in bytes (battery-backed if `battery`).
    prg_ram: usize,
    battery: bool,
    vertical: bool,
}

/// Like Salamander: 8 KiB of PRG-RAM without a battery, vertical mirroring.
const SALAMANDER: Header = Header { prg_ram: 0x2000, battery: false, vertical: true };
/// No PRG-RAM, horizontal mirroring.
const PLAIN: Header = Header { prg_ram: 0, battery: false, vertical: false };

/// NES 2.0 mapper 73 image with 8 KiB of CHR-RAM, or `chr_rom` 8 KiB units of CHR-ROM.
fn image_with_chr(h: Header, prg: &[u8], chr_rom: usize) -> Vec<u8> {
    let shift = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let (ram, nvram) = if h.battery { (0, shift(h.prg_ram)) } else { (shift(h.prg_ram), 0) };
    let flags6 = 0x90 | u8::from(h.battery) << 1 | u8::from(h.vertical);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom as u8, flags6, 0x48];
    img.extend_from_slice(&[0, 0, nvram << 4 | ram, if chr_rom == 0 { 0x07 } else { 0 }, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    img.extend((0..chr_rom * 0x2000).map(|i| (i * 7) as u8));
    img
}

fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    image_with_chr(h, prg, 0)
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

fn console(h: Header) -> Nes {
    Nes::new(&Cartridge::from_bytes(&image(h, &idle_prg(PRG_BANKS))).unwrap()).unwrap()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &Vrc3 {
    match &nes.bus.mapper {
        Mapper::Vrc3(m) => m,
        _ => panic!("not a VRC3 board"),
    }
}

/// Bank markers at $8000 and $C000.
fn prg_windows(nes: &Nes) -> [u8; 2] {
    [0x8000, 0xC000].map(|a| nes.bus.peek(a))
}

/// Read `addr` with `open_bus` left on the data bus.
fn read_with_bus(nes: &mut Nes, addr: u16, open_bus: u8) -> u8 {
    nes.bus.open_bus = open_bus;
    nes.bus.read_access(addr)
}

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks_take_three_bits() {
    let mut nes = console(SALAMANDER);
    assert_eq!(prg_windows(&nes), [0, 7], "power-on");
    write(&mut nes, 0xF000, 5);
    assert_eq!(prg_windows(&nes), [5, 7]);
    // Bits 3-7 are not bank bits, and the register covers $F000-$FFFF.
    write(&mut nes, 0xFFFF, 0xFA);
    assert_eq!(prg_windows(&nes), [2, 7]);
    assert_eq!(board(&nes).state().prg_bank, 2);
    // $E000 decodes nothing, and the IRQ registers switch no banks.
    for addr in [0xE000, 0xEFFF, 0x8000, 0x9000, 0xA000, 0xB000, 0xC000, 0xD000] {
        write(&mut nes, addr, 0x06);
    }
    assert_eq!(prg_windows(&nes), [2, 7]);
    // Smaller ROMs wrap the bank number and fix their own last bank.
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(PLAIN, &idle_prg(4))).unwrap()).unwrap();
    assert_eq!(prg_windows(&nes), [0, 3]);
    write(&mut nes, 0xF000, 6);
    assert_eq!(prg_windows(&nes), [2, 3]);
}

#[test]
fn chr_ram_is_not_banked_and_mirroring_is_soldered() {
    let mut nes = console(SALAMANDER);
    for addr in [0x0000u16, 0x0400, 0x1000, 0x1FFF] {
        nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, addr as u8 ^ 0x5A);
    }
    // Register writes leave the pattern tables alone.
    write(&mut nes, 0xF000, 3);
    write(&mut nes, 0xE000, 3);
    for addr in [0x0000u16, 0x0400, 0x1000, 0x1FFF] {
        assert_eq!(nes.bus.mapper.chr_peek(usize::from(addr)), addr as u8 ^ 0x5A);
        assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, addr), addr as u8 ^ 0x5A);
    }
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2805), 0x77, "vertical");
    assert_eq!(console(PLAIN).bus.mapper.mirroring(), Mirroring::Horizontal);
}

#[test]
fn unsupported_headers_are_rejected() {
    let nes = |h: Header, prg: &[u8], chr_rom: usize| {
        Nes::new(&Cartridge::from_bytes(&image_with_chr(h, prg, chr_rom)).unwrap())
    };
    // Up to 128 KiB of PRG-ROM, a power of two.
    assert!(nes(SALAMANDER, &idle_prg(16), 0).is_err());
    assert!(nes(SALAMANDER, &idle_prg(6), 0).is_err());
    assert!(nes(SALAMANDER, &idle_prg(1), 0).is_ok());
    // 8 KiB of pattern memory, which the board does not bank.
    assert!(nes(SALAMANDER, &idle_prg(8), 1).is_ok());
    assert!(nes(SALAMANDER, &idle_prg(8), 2).is_err());
    // At most 8 KiB of PRG-RAM.
    assert!(nes(Header { prg_ram: 0x8000, ..SALAMANDER }, &idle_prg(8), 0).is_err());
    assert!(nes(Header { battery: true, ..SALAMANDER }, &idle_prg(8), 0).is_ok());
}

// ---------------------------------------------------------------------- $6000-$7FFF

#[test]
fn prg_ram_is_always_enabled() {
    let mut nes = console(SALAMANDER);
    write(&mut nes, 0x6000, 0x5A);
    write(&mut nes, 0x7FFF, 0xA5);
    // No register touches it.
    for addr in [0x8000, 0xC000, 0xD000, 0xE000, 0xF000] {
        write(&mut nes, addr, 0);
    }
    assert_eq!([nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)], [0x5A, 0xA5]);
    // Battery-backed RAM is saved.
    let mut nes = console(Header { battery: true, ..SALAMANDER });
    write(&mut nes, 0x7FFF, 0xA5);
    assert_eq!(nes.battery_ram()[0x1FFF], 0xA5);
}

#[test]
fn missing_ram_is_open_bus() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x6000, 0x3C);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x61), 0x61);
    assert_eq!(prg_windows(&nes), [0, 7], "the write reached no register");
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

fn set_latch(nes: &mut Nes, value: u16) {
    for (i, addr) in [0x8000, 0x9000, 0xA000, 0xB000].into_iter().enumerate() {
        // The upper nibble of each write is not a latch bit.
        write(nes, addr, 0xF0 ^ (value >> (4 * i)) as u8);
    }
}

#[test]
fn latch_takes_a_nibble_from_each_register() {
    let mut nes = console(SALAMANDER);
    set_latch(&mut nes, 0x9F00);
    assert_eq!(board(&nes).state().irq_latch, 0x9F00);
    // Each register covers its 4 KiB.
    write(&mut nes, 0x8FFF, 0x0C);
    write(&mut nes, 0xA123, 0x01);
    assert_eq!(board(&nes).state().irq_latch, 0x910C);
    // Writing the latch leaves a running counter alone.
    write(&mut nes, 0xC000, 0x02);
    assert_eq!(counter(&nes), 0x910C);
    set_latch(&mut nes, 0x1234);
    assert_eq!(counter(&nes), 0x910C);
}

#[test]
fn counter_raises_the_irq_every_10000_minus_latch_cycles() {
    for latch in [0xFFFFu16, 0xFFFE, 0xFF00, 0x9F00, 0x1234, 0] {
        let mut nes = console(SALAMANDER);
        set_latch(&mut nes, latch);
        // The write cycle's clock comes before the write; the next one sees the counter at the
        // latch, and the ($10000 - latch)th finds it at $FFFF. The CPU sees the IRQ at the end
        // of that cycle.
        write(&mut nes, 0xC000, 0x02);
        let period = 0x10000 - u64::from(latch);
        assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(period + 1), "latch {latch:04X}");
        assert_eq!(counter(&nes), latch, "the wrap reloads the latch");
        if period > 2 {
            run_cycles(&mut nes, 2);
            assert_eq!(counter(&nes), latch + 2);
        }
    }
}

#[test]
fn eight_bit_mode_counts_and_reloads_the_low_byte_only() {
    let mut nes = console(SALAMANDER);
    set_latch(&mut nes, 0x34F0);
    // The reload takes all 16 bits, whatever the mode.
    write(&mut nes, 0xC000, 0x07);
    assert_eq!(counter(&nes), 0x34F0);
    // A latch whose high byte changed shows that the wrap reloads the low byte only, and the
    // high byte does not count.
    set_latch(&mut nes, 0x01E0);
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x100 - 0xF0 + 1));
    assert_eq!(counter(&nes), 0x34E0);
    // Acknowledged with A set, it goes on: $20 cycles from the reload to the next wrap.
    write(&mut nes, 0xD000, 0);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x20));
    assert_eq!(counter(&nes), 0x34E0);
    // Back to 16 bits: the high byte counts again, from the latch.
    write(&mut nes, 0xC000, 0x02);
    assert_eq!(counter(&nes), 0x01E0);
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(0x10000 - 0x01E0 + 1));
}

#[test]
fn mode_switch_without_reload_keeps_the_count() {
    let mut nes = console(SALAMANDER);
    set_latch(&mut nes, 0x12FE);
    write(&mut nes, 0xC000, 0x03);
    run_cycles(&mut nes, 1);
    assert_eq!(counter(&nes), 0x12FE);
    // In 16-bit mode the low byte carries into the high byte...
    run_cycles(&mut nes, 3);
    assert_eq!(counter(&nes), 0x1301);
    assert!(!nes.bus.mapper.irq_line());
    // ...which a control write with E clear neither reloads nor counts, and it acknowledges.
    write(&mut nes, 0xC000, 0x05);
    run_cycles(&mut nes, 100);
    assert_eq!(counter(&nes), 0x1302);
    // $D000 copies A into E: the counter runs on, now in 8-bit mode, from where it was.
    write(&mut nes, 0xD000, 0);
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x100 - 0x02 + 1));
    assert_eq!(counter(&nes), 0x13FE);
}

#[test]
fn acknowledge_copies_a_into_e() {
    let mut nes = console(SALAMANDER);
    set_latch(&mut nes, 0xFF00);
    // A clear (like Salamander): the acknowledgement stops the counter.
    write(&mut nes, 0xC000, 0x02);
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x101));
    run_cycles(&mut nes, 10);
    write(&mut nes, 0xD000, 0xFF);
    assert!(!nes.bus.mapper.irq_line());
    // The write cycle counted too.
    let held = counter(&nes);
    assert_eq!(held, 0xFF00 + 11);
    assert_eq!(cycles_until_irq(&mut nes, 1000), None);
    assert_eq!(counter(&nes), held);
    // Another acknowledgement does not start it again.
    write(&mut nes, 0xD000, 0);
    assert_eq!(cycles_until_irq(&mut nes, 1000), None);
    // A set: the counter runs on without a reload, so the next IRQ comes a period after the
    // last one.
    write(&mut nes, 0xC000, 0x03);
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x101));
    run_cycles(&mut nes, 0x80);
    write(&mut nes, 0xD000, 0);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x100 - 0x80));
}

#[test]
fn irq_stays_asserted_until_c000_or_d000_is_written() {
    let mut nes = console(SALAMANDER);
    set_latch(&mut nes, 0xFFF0);
    write(&mut nes, 0xC000, 0x02);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(0x11));
    // The counter wraps again and again; the IRQ stays, whatever else is written.
    run_cycles(&mut nes, 1000);
    set_latch(&mut nes, 0x1000);
    write(&mut nes, 0xE000, 0);
    write(&mut nes, 0xF000, 1);
    assert!(nes.bus.mapper.irq_line());
    // 1001 clocks from the reload, the write cycle's included, with the old latch.
    assert_eq!(counter(&nes), 0xFFF0 + 1001 % 0x10);
    // A control write acknowledges it, even with E clear.
    write(&mut nes, 0xC000, 0);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), None);
}

#[test]
fn counter_holds_while_e_is_clear() {
    let mut nes = console(SALAMANDER);
    set_latch(&mut nes, 0xFFFF);
    // A alone does nothing.
    write(&mut nes, 0xC000, 0x01);
    assert_eq!(cycles_until_irq(&mut nes, 1000), None);
    assert_eq!(counter(&nes), 0, "nothing reloaded it");
    write(&mut nes, 0xC000, 0x06);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(2));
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
const STA_ZP: u8 = 0x85;
const STA_ABS: u8 = 0x8D;
const STA_ABS_X: u8 = 0x9D;
const BIT_ABS: u8 = 0x2C;
const AND_IMM: u8 = 0x29;
const ORA_IMM: u8 = 0x09;
const ORA_ZP: u8 = 0x05;
const EOR_ZP: u8 = 0x45;
const CMP_IMM: u8 = 0xC9;
const INC_ZP: u8 = 0xE6;
const LSR: u8 = 0x4A;
const ASL: u8 = 0x0A;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler acknowledges with a control write, which reloads the counter (several
    /// IRQs per frame); otherwise it acknowledges at $D000, which stops the counter or lets
    /// it run on, as A says.
    pub const REARM: u8 = 0x01;
    /// The main loop switches the PRG bank at $8000 and reads and writes PRG-RAM.
    pub const PRG: u8 = 0x08;
    /// The main loop acknowledges at $D000 now and then, and writes the control register
    /// with E set and clear in turn.
    pub const TOGGLE: u8 = 0x10;
}

/// A program that renders, writes the latch and the control register in every NMI and counts
/// IRQs at $12 (frames at $11). The IRQ handler switches the nametable and the colour emphasis,
/// so that the picture shows when each IRQ came.
fn irq_program(h: Header, latch: u16, control: u8, flags: u8) -> Cartridge {
    const CFG: u16 = 0xFFF0; // latch low, latch high, control, flags
    let mut a = Asm::new(0xC000);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.op(&[LDA_IMM, 0x40]).abs(STA_ABS, 0x4017); // no APU frame IRQ
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("copy").abs(0xBD, 0xFE00).abs(STA_ABS_X, 0x0200).op(&[0xE8]).branch(BNE, "copy"); // OAM table
    // Patterns in CHR-RAM: byte X of page Y is X ^ Y.
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x00]); // LDY #0
    a.label("chr_page").op(&[0x84, 0x00, 0xA2, 0x00]); // STY $00 LDX #0
    a.label("chr").op(&[0x8A, EOR_ZP, 0x00]).abs(STA_ABS, 0x2007).op(&[0xE8]).branch(BNE, "chr");
    a.op(&[0xC8, 0xC0, 0x20]).branch(BNE, "chr_page"); // INY CPY #$20
    // A palette of distinct colours, so that the picture shows which tiles were fetched.
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00]);
    a.label("pal").op(&[0x8A]).abs(STA_ABS, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal");
    // Different tiles in the two CIRAM pages.
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x08, 0xA2, 0x00]); // LDY #8 LDX #0: 8 x 256 bytes
    a.label("nt").op(&[0x8A, 0xC0, 0x05, 0x6A]).abs(STA_ABS, 0x2007); // TXA CPY #5 ROR A
    a.op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt"); // INX, DEY
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000); // NMI on, sprites at $1000
    a.op(&[LDA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI
    a.label("main").op(&[INC_ZP, 0x10]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PRG]).branch(BEQ, "no_prg");
    a.op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0xF000);
    a.abs(LDA_ABS, 0x8000).abs(STA_ABS, 0x0300);
    a.abs(LDA_ABS, 0x6123).abs(STA_ABS, 0x0301).op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0x6123);
    a.label("no_prg").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::TOGGLE]).branch(BEQ, "main");
    // Every 16 loops, alternately: acknowledge at $D000, or write the control register with E
    // taken from bit 4 of the loop count.
    a.op(&[LDA_ZP, 0x10, AND_IMM, 0x0F, CMP_IMM, 0x08]).branch(BNE, "no_ack");
    a.abs(STA_ABS, 0xD000).jump("main");
    a.label("no_ack").op(&[CMP_IMM, 0]).branch(BNE, "main");
    a.op(&[LDA_ZP, 0x10, LSR, LSR, LSR, AND_IMM, 0x02, STA_ZP, 0x01]);
    a.abs(LDA_ABS, CFG + 2).op(&[AND_IMM, 0xFD, ORA_ZP, 0x01]).abs(STA_ABS, 0xC000);
    a.jump("main");

    a.label("nmi").op(&[0x48, INC_ZP, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000).op(&[LDA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    // The latch, a nibble per register (the upper nibbles are ignored).
    a.abs(LDA_ABS, CFG).abs(STA_ABS, 0x8000).op(&[LSR, LSR, LSR, LSR]).abs(STA_ABS, 0x9000);
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0xA000).op(&[LSR, LSR, LSR, LSR]).abs(STA_ABS, 0xB000);
    a.abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0xC000);
    a.op(&[0x68, 0x40]); // PLA RTI

    a.label("irq").op(&[0x48, INC_ZP, 0x12]);
    a.op(&[LDA_ZP, 0x12, AND_IMM, 1, ORA_IMM, 0x88]).abs(STA_ABS, 0x2000);
    a.op(&[LDA_ZP, 0x12, ASL, ASL, ASL, ASL, ASL, ORA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::REARM]).branch(BEQ, "ack");
    a.abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0xC000).op(&[0x68, 0x40]);
    a.label("ack").abs(STA_ABS, 0xD000).op(&[0x68, 0x40]);
    let (code, labels) = a.finish();

    let mut prg = idle_prg(PRG_BANKS);
    let last = (PRG_BANKS - 1) * 0x4000;
    prg[last..last + code.len()].copy_from_slice(&code);
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8, (i * 13) as u8];
        prg[last + 0x3E00 + i * 4..][..4].copy_from_slice(&s);
    }
    prg[last + 0x3FF0..][..4].copy_from_slice(&[latch as u8, (latch >> 8) as u8, control, flags]);
    let vectors = [labels["nmi"], labels["reset"], labels["irq"]];
    for (i, v) in vectors.iter().enumerate() {
        prg[last + 0x3FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    Cartridge::from_bytes(&image(h, &prg)).unwrap()
}

/// The board state with the counter as of now: the cycle up to which it was last clocked
/// depends on how often it was brought up to date, which the program cannot see.
fn board_view(nes: &Nes) -> String {
    let MapperSnapshot::Vrc3 { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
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
    let variants: &[(&str, u16, u8, u8)] = &[
        ("like Salamander", 0x9F00, 0x02, PRG),
        ("re-armed", 0xF000, 0x02, REARM | PRG),
        ("runs on", 0xF800, 0x03, PRG),
        ("IRQ storm", 0xFFFF, 0x03, 0),
        ("8-bit, runs on", 0x1280, 0x07, PRG),
        ("8-bit, re-armed", 0x00C0, 0x06, REARM | TOGGLE),
        ("toggled", 0xFF00, 0x03, TOGGLE | PRG),
        ("8-bit, toggled", 0x3390, 0x07, TOGGLE | PRG),
    ];
    for &(what, latch, control, flags) in variants {
        let irqs = compare_with_lockstep(&irq_program(SALAMANDER, latch, control, flags), 12, what);
        assert!(irqs != 0, "{what}: no IRQs");
    }
}

#[test]
fn irq_program_takes_one_irq_per_frame() {
    let cart = irq_program(SALAMANDER, 0x9F00, 0x02, 0);
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..16 {
        nes.run_frame();
    }
    let (frames, irqs) = (nes.bus.peek(0x11), nes.bus.peek(0x12));
    assert!(frames >= 6 && irqs.abs_diff(frames) <= 1, "frames {frames}, IRQs {irqs}");
}

#[test]
fn save_state_keeps_the_running_counter() {
    let cart = irq_program(SALAMANDER, 0x1280, 0x07, flag::PRG);
    let mut nes = Nes::new(&cart).unwrap();
    // The program takes some 4 frames to fill CHR-RAM.
    for _ in 0..7 {
        nes.run_frame();
    }
    // In the middle of a frame, with the counter running.
    for _ in 0..3000 {
        nes.step();
    }
    assert!(board(&nes).state().irq_control != 0);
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
