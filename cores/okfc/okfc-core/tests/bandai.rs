//! Mapper 16 (Bandai FCG-1/2, LZ93D50): banking, register ranges per submapper, mirroring,
//! the CPU-cycle IRQ counter (its exact timing, and the lazy counting against a counter
//! clocked in every cycle), the 24C02 EEPROM as battery data, and save states; mapper 159,
//! the LZ93D50 with an X24C01 EEPROM; mapper 153, the LZ93D50 with WRAM and an outer PRG bank;
//! mapper 157, the Datach, with two EEPROMs on one SDA and its barcode reader.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::bandai::Bandai;
use okfc_core::mapper::barcode::{MARGIN_MODULES, MODULE_CYCLES};
use okfc_core::mapper::{Mapper, MapperSnapshot};

/// 16 KiB PRG-ROM banks of the test board (128 KiB).
const PRG_BANKS: usize = 8;
/// 1 KiB CHR-ROM banks (64 KiB).
const CHR_BANKS: usize = 64;

/// The header of the test image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Board {
    /// iNES 1.0 (submapper 0: both register ranges, latch, EEPROM), with the battery flag.
    Ines,
    /// NES 2.0 submapper 4.
    Fcg,
    /// NES 2.0 submapper 5, with or without a 256-byte EEPROM.
    Lz93d50 { eeprom: bool },
    /// NES 2.0 mapper 159, with 128 bytes of PRG-NVRAM (the X24C01).
    X24c01,
    /// NES 2.0 mapper 153, with 8 KiB of PRG-NVRAM (the WRAM) and 8 KiB of CHR-RAM.
    Wram,
    /// NES 2.0 mapper 157, with 8 KiB of CHR-RAM, and with 128 bytes of PRG-NVRAM for the
    /// cartridge's X24C01 or none.
    Datach { x24c01: bool },
}

impl Board {
    /// Base address of the registers that every board of this kind decodes.
    fn regs(self) -> u16 {
        if self == Board::Fcg { 0x6000 } else { 0x8000 }
    }
}

/// Mapper 16 (or 159) image with vertical mirroring: 16 KiB PRG banks starting with their bank
/// number, 1 KiB CHR banks with their number in the first byte and a pattern elsewhere.
fn image(board: Board, prg: &[u8]) -> Vec<u8> {
    let (flags6, flags7, sub, nvram) = match board {
        Board::Ines => (0x03, 0x10, 0, 0),
        Board::Fcg => (0x01, 0x18, 4, 0),
        Board::Lz93d50 { eeprom: false } => (0x01, 0x18, 5, 0),
        // 64 << 2 = 256 bytes of PRG-NVRAM.
        Board::Lz93d50 { eeprom: true } => (0x03, 0x18, 5, 0x20),
        // Mapper $9F; 64 << 1 = 128 bytes of PRG-NVRAM.
        Board::X24c01 => (0xF3, 0x98, 0, 0x10),
        // Mapper $99; 64 << 7 = 8 KiB of PRG-NVRAM.
        Board::Wram => (0x93, 0x98, 0, 0x70),
        // Mapper $9D.
        Board::Datach { x24c01: false } => (0xD1, 0x98, 0, 0),
        Board::Datach { x24c01: true } => (0xD3, 0x98, 0, 0x10),
    };
    let chr_rom_banks = if matches!(board, Board::Wram | Board::Datach { .. }) { 0 } else { CHR_BANKS };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, (chr_rom_banks / 8) as u8, flags6, flags7];
    // 64 << 7 = 8 KiB of CHR-RAM without CHR-ROM.
    let chr_ram = if chr_rom_banks == 0 { 0x07 } else { 0 };
    img.extend_from_slice(&[sub << 4, 0, nvram, chr_ram, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    for bank in 0..chr_rom_banks {
        img.push(bank as u8);
        img.extend((1..0x400u32).map(|i| (i.wrapping_mul(37) ^ (i >> 3) ^ (bank as u32 * 11)) as u8));
    }
    img
}

/// PRG with bank markers and vectors pointing at an endless loop at $C001.
fn idle_prg() -> Vec<u8> {
    let mut prg = vec![0xEA; PRG_BANKS * 0x4000];
    for b in 0..PRG_BANKS {
        prg[b * 0x4000] = b as u8;
    }
    let last = (PRG_BANKS - 1) * 0x4000;
    prg[last + 1..last + 4].copy_from_slice(&[0x4C, 0x01, 0xC0]); // $C001: JMP $C001
    prg[last + 0x3FFA..].copy_from_slice(&[0x01, 0xC0, 0x01, 0xC0, 0x01, 0xC0]);
    prg
}

fn console(board: Board) -> Nes {
    Nes::new(&Cartridge::from_bytes(&image(board, &idle_prg())).unwrap()).unwrap()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &Bandai {
    match &nes.bus.mapper {
        Mapper::Bandai(m) => m,
        _ => panic!("not a Bandai board"),
    }
}

/// Bank markers at $8000 and $C000.
fn prg_windows(nes: &Nes) -> [u8; 2] {
    [nes.bus.peek(0x8000), nes.bus.peek(0xC000)]
}

/// CHR bank visible in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|i| nes.bus.mapper.ppu_peek(i as u16 * 0x400))
}

#[test]
fn prg_and_chr_banks() {
    let mut nes = console(Board::Lz93d50 { eeprom: false });
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (16, "Bandai LZ93D50"));
    assert_eq!(prg_windows(&nes), [0, 7], "power-on: bank 0, then the last bank");
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
    write(&mut nes, 0x8008, 3);
    assert_eq!(prg_windows(&nes), [3, 7]);
    assert_eq!(nes.bus.read_access(0x8000), 3, "fastmem view follows the switch");
    // Four bits select the bank, which wraps at the bank count; the registers repeat every
    // 16 bytes.
    write(&mut nes, 0xFFF8, 0xFE);
    assert_eq!(prg_windows(&nes), [14 % PRG_BANKS as u8, 7]);
    for (i, v) in [40u8, 41, 9, 63, 200, 1, 2, 3].into_iter().enumerate() {
        write(&mut nes, 0x8000 + 0x10 * (i as u16 % 3) + i as u16, v);
    }
    assert_eq!(chr_windows(&nes), [40, 41, 9, 63, 200 % CHR_BANKS as u8, 1, 2, 3]);
    let view = nes.bus.mapper.chr_view();
    for addr in 0..0x2000u16 {
        assert_eq!(view.read(addr), nes.bus.mapper.ppu_peek(addr), "${addr:04X}");
    }
}

#[test]
fn register_ranges_follow_the_submapper() {
    for (b, at_6000, at_8000) in
        [(Board::Fcg, true, false), (Board::Lz93d50 { eeprom: false }, false, true), (Board::Ines, true, true)]
    {
        let mut nes = console(b);
        write(&mut nes, 0x7FF8, 1);
        assert_eq!(prg_windows(&nes)[0], u8::from(at_6000), "{b:?}: $7FF8");
        write(&mut nes, 0xC008, 2);
        assert_eq!(prg_windows(&nes)[0], if at_8000 { 2 } else { u8::from(at_6000) }, "{b:?}: $C008");
        // Writes below $6000 reach no register.
        write(&mut nes, 0x5008, 5);
        assert_ne!(prg_windows(&nes)[0], 5, "{b:?}: $5008");
        // No PRG-RAM, even where the iNES header implies 8 KiB.
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0, "{b:?}");
    }
}

#[test]
fn mirroring_register() {
    let mut nes = console(Board::Fcg);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical, "from the header at power-on");
    for (v, m) in [
        (1, Mirroring::Horizontal),
        (2, Mirroring::SingleScreenLow),
        (3, Mirroring::SingleScreenHigh),
        (4, Mirroring::Vertical),
    ] {
        write(&mut nes, 0x6009, v);
        assert_eq!(nes.bus.mapper.mirroring(), m, "${v:02X}");
    }
}

#[test]
fn unsupported_headers_are_rejected() {
    let base = image(Board::Lz93d50 { eeprom: false }, &idle_prg());
    let rejected = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut img = base.clone();
        edit(&mut img);
        Mapper::new(&Cartridge::from_bytes(&img).unwrap()).is_err()
    };
    for sub in [1u8, 2, 3, 6] {
        assert!(rejected(&|img| img[8] = sub << 4), "submapper {sub}");
    }
    // 128 bytes would be an X24C01 (mapper 159), 8 KiB PRG-RAM (mapper 153).
    for nvram in [0x10u8, 0x70] {
        assert!(rejected(&|img| img[10] = nvram), "PRG-NVRAM {nvram:02X}");
        assert!(rejected(&|img| [img[8], img[10]] = [0, nvram]), "submapper 0, PRG-NVRAM {nvram:02X}");
    }
    // 512 KiB of PRG-ROM needs an outer bank (mapper 153).
    assert!(rejected(&|img| {
        img[4] = 32;
        img.splice(16..16, vec![0; 0x60000]);
    }));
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

#[test]
fn latched_counter_raises_the_irq_after_latch_plus_one_cycles() {
    for b in [Board::Lz93d50 { eeprom: false }, Board::Ines] {
        for latch in [0u16, 1, 2, 100, 0x1234, 0xFFFF] {
            let mut nes = console(b);
            nes.bus.end_cycle();
            let r = b.regs();
            write(&mut nes, r + 0xB, latch as u8);
            write(&mut nes, r + 0xC, (latch >> 8) as u8);
            assert_eq!(cycles_until_irq(&mut nes, 1000), None, "{b:?}: the latch alone does nothing");
            // The write cycle's clock comes before the write; the next one sees the counter
            // at `latch`, and the (latch + 1)th sees 0. The CPU sees the IRQ at the end of it.
            write(&mut nes, r + 0xA, 1);
            assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(u64::from(latch) + 2), "{b:?}: latch {latch}");
        }
    }
}

#[test]
fn irq_stays_asserted_until_acknowledged() {
    let mut nes = console(Board::Lz93d50 { eeprom: false });
    write(&mut nes, 0x800B, 10);
    write(&mut nes, 0x800A, 1);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(12));
    // The counter wraps and counts on; the IRQ stays.
    for _ in 0..70_000 {
        nes.bus.end_cycle();
    }
    assert!(nes.bus.mapper.irq_line());
    assert_eq!(counter(&nes), 0xFFFFu16.wrapping_sub(70_000u32 as u16));
    // A write acknowledges it; with bit 0 clear the counter stops.
    write(&mut nes, 0x800A, 0);
    assert!(!nes.bus.mapper.irq_line());
    let held = counter(&nes);
    assert_eq!(cycles_until_irq(&mut nes, 70_000), None);
    assert_eq!(counter(&nes), held, "{held:04X}");
    // Acknowledging with bit 0 set reloads the latch and counts again.
    write(&mut nes, 0x800A, 1);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(12));
    write(&mut nes, 0x800A, 1);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(12));
}

#[test]
fn fcg_counter_is_written_directly() {
    let mut nes = console(Board::Fcg);
    write(&mut nes, 0x600B, 0x34);
    write(&mut nes, 0x600C, 0x12);
    assert_eq!(counter(&nes), 0x1234);
    // Enabled in this cycle, so the next one is the first to count.
    write(&mut nes, 0x600A, 1);
    for _ in 0..101 {
        nes.bus.end_cycle();
    }
    assert_eq!(counter(&nes), 0x1234 - 100);
    // Writing it while counting changes the running counter: 50 counts from the next cycle.
    write(&mut nes, 0x600B, 50);
    write(&mut nes, 0x600C, 0);
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(52));
    // Acknowledging does not reload: the counter went on from $FFFF, and the write cycle
    // counts too, so the next IRQ comes after 65536 more cycles.
    write(&mut nes, 0x600A, 1);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(0x10000));
    // Disabled, the counter holds.
    write(&mut nes, 0x600A, 0);
    let held = counter(&nes);
    for _ in 0..5000 {
        nes.bus.end_cycle();
    }
    assert_eq!(counter(&nes), held);
    assert!(!nes.bus.mapper.irq_line());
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
const INC_ZP: u8 = 0xE6;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler starts the counter again from the short reload value (several IRQs
    /// per frame).
    pub const REARM: u8 = 0x01;
    /// The IRQ handler only acknowledges, leaving the counter running (the LZ93D50 reloads
    /// the latch; the FCG counts on from $FFFF).
    pub const RUN_ON: u8 = 0x02;
    /// The IRQ handler switches the background's first CHR bank and the mirroring (the
    /// picture depends on the IRQ timing).
    pub const CHR: u8 = 0x04;
    /// The main loop switches PRG banks and reads from them.
    pub const PRG: u8 = 0x08;
    /// The main loop drives the EEPROM port and reads it back.
    pub const EEPROM: u8 = 0x10;
}

/// A program that renders, starts the IRQ counter with `latch` in every NMI and counts IRQs
/// at $12 (frames at $11). Registers are written at `board.regs()`.
fn irq_program(board: Board, latch: u16, reload: u8, flags: u8) -> Cartridge {
    const CFG: u16 = 0xFFF0; // latch low, latch high, reload, flags
    let r = board.regs();
    let mut a = Asm::new(0xC000);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.op(&[LDA_IMM, 0x40]).abs(STA_ABS, 0x4017); // no APU frame IRQ
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("copy").abs(0xBD, 0xFE00).abs(STA_ABS_X, 0x0200).op(&[0xE8]).branch(BNE, "copy"); // OAM table
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("chr").op(&[0x8A]).abs(STA_ABS_X, r).op(&[0xE8, 0xE0, 0x08]).branch(BNE, "chr"); // TXA, INX, CPX #8
    // A palette of distinct colours, so that the picture shows which tiles were fetched.
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00]);
    a.label("pal").op(&[0x8A]).abs(STA_ABS, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal");
    // Different tiles in the two CIRAM pages (vertical mirroring), so that the single-screen
    // modes show which one is selected.
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x08, 0xA2, 0x00]); // LDY #8 LDX #0: 8 x 256 bytes
    a.label("nt").op(&[0x8A, 0xC0, 0x05, 0x6A]).abs(STA_ABS, 0x2007); // TXA CPY #5 ROR A
    a.op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt"); // INX, DEY
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000); // NMI on, sprites at $1000
    a.op(&[LDA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI
    a.label("main").op(&[INC_ZP, 0x10]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PRG]).branch(BEQ, "no_prg");
    a.op(&[LDA_ZP, 0x10, AND_IMM, 7]).abs(STA_ABS, r + 8);
    a.abs(LDA_ABS, 0x8000).abs(STA_ABS, 0x0300);
    a.label("no_prg").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::EEPROM]).branch(BEQ, "main");
    a.op(&[LDA_ZP, 0x10, AND_IMM, 0xE0]).abs(STA_ABS, r + 0xD);
    a.abs(LDA_ABS, 0x6000).abs(STA_ABS, 0x0301);
    a.jump("main");

    a.label("nmi").op(&[0x48, INC_ZP, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, r).abs(STA_ABS, r + 9);
    // Stop the counter (FCG games do before setting it), set it, start it.
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, r + 0xA);
    a.abs(LDA_ABS, CFG).abs(STA_ABS, r + 0xB).abs(LDA_ABS, CFG + 1).abs(STA_ABS, r + 0xC);
    a.op(&[LDA_IMM, 1]).abs(STA_ABS, r + 0xA);
    a.op(&[0x68, 0x40]); // PLA RTI

    a.label("irq").op(&[0x48, INC_ZP, 0x12]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::RUN_ON]).branch(BEQ, "stop");
    a.op(&[LDA_IMM, 1]).abs(STA_ABS, r + 0xA).jump("irq_chr");
    a.label("stop").op(&[LDA_IMM, 0]).abs(STA_ABS, r + 0xA);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::REARM]).branch(BEQ, "irq_chr");
    a.abs(LDA_ABS, CFG + 2).abs(STA_ABS, r + 0xB).op(&[LDA_IMM, 0]).abs(STA_ABS, r + 0xC);
    a.op(&[LDA_IMM, 1]).abs(STA_ABS, r + 0xA);
    a.label("irq_chr").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::CHR]).branch(BEQ, "done");
    a.op(&[LDA_ZP, 0x12]).abs(STA_ABS, r).op(&[AND_IMM, 3]).abs(STA_ABS, r + 9);
    a.label("done").op(&[0x68, 0x40]);
    let (code, labels) = a.finish();

    let mut prg = idle_prg();
    let last = (PRG_BANKS - 1) * 0x4000;
    prg[last..last + code.len()].copy_from_slice(&code);
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8, (i * 13) as u8];
        prg[last + 0x3E00 + i * 4..][..4].copy_from_slice(&s);
    }
    prg[last + 0x3FF0..][..4].copy_from_slice(&[latch as u8, (latch >> 8) as u8, reload, flags]);
    let vectors = [labels["nmi"], labels["reset"], labels["irq"]];
    for (i, v) in vectors.iter().enumerate() {
        prg[last + 0x3FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    Cartridge::from_bytes(&image(board, &prg)).unwrap()
}

/// The board state with the counter as of now: the cycle up to which it was last clocked
/// depends on how often it was brought up to date, which the program cannot see.
fn board_view(nes: &Nes) -> String {
    let (mut state, rest) = match nes.bus.mapper.snapshot() {
        MapperSnapshot::Bandai { state, eeprom, .. } => (state, format!("{eeprom:?}")),
        MapperSnapshot::BandaiWram { state, wram_enabled, .. } => (state, format!("WRAM {wram_enabled}")),
        MapperSnapshot::Datach { state, datach, .. } => (state, format!("{datach:?}")),
        s => panic!("{s:?}"),
    };
    state.irq_counter = board(nes).irq_counter_at(nes.cycles());
    state.irq_synced = 0;
    format!("{state:?} {rest}")
}

/// Run `cart` with lazy counting and with the counter (and the PPU) caught up in every cycle;
/// both must behave identically. Returns whether the program took IRQs.
fn compare_with_lockstep(cart: &Cartridge, frames: u64, what: &str) -> bool {
    let mut lazy = Nes::new(cart).unwrap();
    let mut slow = Nes::new(cart).unwrap();
    slow.bus.set_ppu_lockstep(true);
    // Tiles in the CHR-RAM of mapper 153 (CHR-ROM ignores the writes).
    for nes in [&mut lazy, &mut slow] {
        for addr in 0..0x2000u16 {
            nes.bus.mapper.ppu_write(addr, (addr.wrapping_mul(37) ^ addr >> 4) as u8);
        }
    }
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

#[test]
fn lazy_counter_matches_one_clocked_every_cycle() {
    use flag::*;
    let lz = Board::Lz93d50 { eeprom: true };
    let variants: &[(&str, Board, u16, u8, u8)] = &[
        ("one IRQ per frame", lz, 6000, 0, CHR | PRG),
        ("re-armed", lz, 2000, 150, REARM | CHR),
        ("IRQ storm", lz, 0, 0, REARM | CHR),
        ("latch reloads", lz, 900, 0, RUN_ON | CHR | EEPROM),
        ("FCG re-armed", Board::Fcg, 3000, 255, REARM | CHR | PRG),
        ("FCG runs on", Board::Fcg, 700, 0, RUN_ON | CHR),
        ("iNES", Board::Ines, 4000, 200, REARM | CHR | EEPROM),
        ("mapper 159", Board::X24c01, 2500, 0, REARM | CHR | PRG | EEPROM),
        // 128 KiB of PRG-ROM: the IRQ handler's writes to $x0 select no other half.
        ("mapper 153", Board::Wram, 3000, 200, REARM | CHR | PRG | EEPROM),
        // The IRQ handler's writes to $x0 clock the X24C01, and the main loop reads the
        // barcode reader.
        ("mapper 157", Board::Datach { x24c01: true }, 2500, 100, REARM | CHR | PRG | EEPROM),
    ];
    for &(what, b, latch, reload, flags) in variants {
        assert!(compare_with_lockstep(&irq_program(b, latch, reload, flags), 8, what), "{what}: no IRQs");
    }
}

#[test]
fn irq_program_takes_one_irq_per_frame() {
    let cart = irq_program(Board::Lz93d50 { eeprom: false }, 6000, 0, flag::CHR);
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    let (frames, irqs) = (nes.bus.peek(0x11), nes.bus.peek(0x12));
    assert!(frames >= 6 && irqs.abs_diff(frames) <= 1, "frames {frames}, IRQs {irqs}");
}

#[test]
fn save_state_keeps_the_running_counter() {
    let cart = irq_program(Board::Fcg, 2500, 120, flag::REARM | flag::CHR);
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
    for frame in 0..4 {
        nes.run_frame();
        loaded.run_frame();
        assert!(nes.save_state() == loaded.save_state(), "frame {frame}");
    }
}

// ---------------------------------------------------------------------- EEPROM

/// The game's side of the I²C bus, through $xD (bit 5 SCL, bit 6 SDA, bit 7 read) and bit 4
/// of $6000 reads.
struct Master<'a> {
    nes: &'a mut Nes,
    port: u16,
    /// SCL is bit 3 of $8000-$8003 instead, as for the X24C01 of the Datach's cartridge.
    chr_scl: bool,
}

impl<'a> Master<'a> {
    fn new(nes: &'a mut Nes, port: u16) -> Self {
        Self { nes, port, chr_scl: false }
    }

    /// The Datach's cartridge EEPROM, as Battle Rush drives it.
    fn cart(nes: &'a mut Nes) -> Self {
        Self { nes, port: 0x800D, chr_scl: true }
    }

    fn lines(&mut self, scl: bool, sda: bool, read: bool) {
        if !self.chr_scl {
            let v = u8::from(scl) << 5 | u8::from(sda) << 6 | u8::from(read) << 7;
            self.nes.bus.write_access(self.port, v);
            return;
        }
        // Two registers: SDA changes while SCL is low, before it rises or after it falls.
        let sda_port = |m: &mut Self| m.nes.bus.write_access(m.port, u8::from(sda) << 6 | u8::from(read) << 7);
        let scl_regs = |m: &mut Self| {
            for r in 0x8000..0x8004 {
                m.nes.bus.write_access(r, u8::from(scl) << 3);
            }
        };
        if scl {
            sda_port(self);
            scl_regs(self);
        } else {
            scl_regs(self);
            sda_port(self);
        }
    }

    fn start(&mut self) {
        self.lines(false, true, false);
        self.lines(true, true, false);
        self.lines(true, false, false);
        self.lines(false, false, false);
    }

    fn stop(&mut self) {
        self.lines(false, false, false);
        self.lines(true, false, false);
        self.lines(true, true, false);
    }

    /// One clock; returns SDA as read while SCL is high.
    fn clock(&mut self, sda: bool, read: bool) -> bool {
        self.lines(false, sda, read);
        self.lines(true, sda, read);
        let seen = self.nes.bus.read_access(0x6000) & 0x10 != 0;
        self.lines(false, sda, read);
        seen
    }

    fn send(&mut self, byte: u8) -> bool {
        for i in (0..8).rev() {
            self.clock(byte >> i & 1 != 0, false);
        }
        !self.clock(true, true)
    }

    fn receive(&mut self, ack: bool) -> u8 {
        let byte = (0..8).fold(0, |b, _| b << 1 | u8::from(self.clock(true, true)));
        self.clock(!ack, false);
        byte
    }

    /// The X24C01 takes and sends bytes LSB first.
    fn send_lsb_first(&mut self, byte: u8) -> bool {
        self.send(byte.reverse_bits())
    }

    fn receive_lsb_first(&mut self, ack: bool) -> u8 {
        self.receive(ack).reverse_bits()
    }
}

#[test]
fn eeprom_holds_the_saves() {
    for (b, port) in [(Board::Lz93d50 { eeprom: true }, 0x800D), (Board::Ines, 0x600D)] {
        let mut nes = console(b);
        assert_eq!(nes.battery_ram(), vec![0xFF; 256], "{b:?}: an erased 24C02 is the battery data");
        let mut m = Master::new(&mut nes, port);
        m.start();
        assert!(m.send(0xA0) && m.send(0x40), "{b:?}: acknowledged");
        assert!(m.send(0x11) && m.send(0x22));
        m.stop();
        let mut expected = vec![0xFF; 256];
        expected[0x40..0x42].copy_from_slice(&[0x11, 0x22]);
        assert_eq!(nes.battery_ram(), expected, "{b:?}");

        // The data survives a power cycle and a save state, and loads from a save file.
        nes.power_on();
        assert_eq!(nes.battery_ram(), expected, "{b:?}: power cycle");
        let state = nes.save_state();
        nes.load_battery_ram(&[0x5A; 300]);
        assert_eq!(nes.battery_ram(), vec![0x5A; 256], "{b:?}: bytes past the EEPROM are ignored");
        nes.load_state(&state).unwrap();
        assert_eq!(nes.battery_ram(), expected, "{b:?}: save state");

        let mut m = Master::new(&mut nes, port);
        m.start();
        assert!(m.send(0xA0) && m.send(0x41));
        m.start();
        assert!(m.send(0xA1));
        assert_eq!((m.receive(true), m.receive(false)), (0x22, 0xFF), "{b:?}: random read");
        m.stop();
    }
}

#[test]
fn eeprom_port_reads_and_boards_without_one() {
    let mut nes = console(Board::Lz93d50 { eeprom: true });
    // Bit 4 is the EEPROM's SDA (released: 1), bit 3 reads 0, the rest is open bus.
    nes.bus.open_bus = 0xFF;
    assert_eq!(nes.bus.read_access(0x6000), 0xF7);
    nes.bus.open_bus = 0x60;
    assert_eq!(nes.bus.read_access(0x7FFF), 0x70);

    for b in [Board::Lz93d50 { eeprom: false }, Board::Fcg] {
        let mut nes = console(b);
        assert!(nes.battery_ram().is_empty(), "{b:?}");
        nes.bus.open_bus = 0xFF;
        // The LZ93D50 still drives bits 3 and 4; the FCG drives nothing.
        let expected = if b == Board::Fcg { 0xFF } else { 0xE7 };
        assert_eq!(nes.bus.read_access(0x6000), expected, "{b:?}");
        let mut m = Master::new(&mut nes, b.regs() + 0xD);
        m.start();
        m.send(0xA0);
        m.stop();
        assert_eq!(nes.bus.read_access(0x6000), expected, "{b:?}: no EEPROM drives bit 4");
    }
}

// ---------------------------------------------------------------------- mapper 159

#[test]
fn mapper_159_is_the_lz93d50_with_an_x24c01() {
    let mut nes = console(Board::X24c01);
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (159, "Bandai LZ93D50 (X24C01)"));
    // The LZ93D50's registers: at $8000-$FFFF only, with the latched counter.
    write(&mut nes, 0x7FF8, 1);
    write(&mut nes, 0xC008, 2);
    write(&mut nes, 0x8003, 50);
    assert_eq!((prg_windows(&nes), chr_windows(&nes)[3]), ([2, 7], 50));
    write(&mut nes, 0x800B, 10);
    write(&mut nes, 0x800A, 1);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(12));
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
    assert_eq!(nes.battery_ram(), vec![0xFF; 128], "an erased X24C01 is the battery data");
}

#[test]
fn x24c01_holds_the_saves() {
    let mut nes = console(Board::X24c01);
    // As the games write: the address byte (R/W = 0) right after START, then one data byte,
    // each acknowledged.
    for (addr, value) in [(0x00u8, 0x12u8), (0x01, 0x34), (0x7F, 0x81)] {
        let mut m = Master::new(&mut nes, 0x800D);
        m.start();
        assert!(m.send_lsb_first(addr) && m.send_lsb_first(value), "${addr:02X} acknowledged");
        m.stop();
    }
    let mut expected = vec![0xFF; 128];
    [expected[0], expected[1], expected[127]] = [0x12, 0x34, 0x81];
    assert_eq!(nes.battery_ram(), expected);

    // The data survives a power cycle and a save state, and loads from a save file.
    nes.power_on();
    assert_eq!(nes.battery_ram(), expected, "power cycle");
    let state = nes.save_state();
    nes.load_battery_ram(&[0x5A; 256]);
    assert_eq!(nes.battery_ram(), vec![0x5A; 128], "bytes past the EEPROM are ignored");
    nes.load_state(&state).unwrap();
    assert_eq!(nes.battery_ram(), expected, "save state");

    // As the games read: the address byte with R/W = 1, then the byte, D0 first in bit 4 of
    // $6000-$7FFF.
    for (addr, value) in [(0x01u8, 0x34u8), (0x7F, 0x81), (0x40, 0xFF)] {
        let mut m = Master::new(&mut nes, 0x800D);
        m.start();
        assert!(m.send_lsb_first(0x80 | addr));
        assert_eq!(m.receive_lsb_first(false), value, "${addr:02X}");
        m.stop();
    }
    // A 24C02's device byte is just an address byte to the X24C01: $A0 sent MSB first is a
    // write to $05, and $10 the data $08.
    let mut m = Master::new(&mut nes, 0x800D);
    m.start();
    assert!(m.send(0xA0) && m.send(0x10));
    m.stop();
    assert_eq!(nes.battery_ram()[0x05], 0x08);
}

#[test]
fn mapper_159_headers_and_states() {
    let base = image(Board::X24c01, &idle_prg());
    let cart = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut img = base.clone();
        edit(&mut img);
        Mapper::new(&Cartridge::from_bytes(&img).unwrap())
    };
    // The board has its X24C01 whatever the header says, except a size that is not one.
    let eeprom = |m: Mapper| m.board_nvram().concat().len();
    assert_eq!(eeprom(cart(&|_| ()).unwrap()), 128);
    assert_eq!(eeprom(cart(&|img| img[10] = 0).unwrap()), 128, "NES 2.0 without PRG-NVRAM");
    assert_eq!(eeprom(cart(&|img| img[7] = 0x90).unwrap()), 128, "iNES 1.0");
    for nvram in [0x20u8, 0x70] {
        assert!(cart(&|img| img[10] = nvram).is_err(), "PRG-NVRAM {nvram:02X}");
    }
    // A 24C02 board's state does not load into an X24C01 board, nor the reverse.
    let mut x24c01 = cart(&|_| ()).unwrap();
    let mut c24c02 = Mapper::new(&Cartridge::from_bytes(&image(Board::Ines, &idle_prg())).unwrap()).unwrap();
    assert!(x24c01.restore(&c24c02.snapshot()).is_err());
    assert!(c24c02.restore(&x24c01.snapshot()).is_err());
    assert!(x24c01.restore(&x24c01.snapshot()).is_ok());
}

// ---------------------------------------------------------------------- mapper 153

/// 16 KiB PRG banks of the mapper 153 test board (512 KiB, as on Famicom Jump II).
const WRAM_PRG_BANKS: usize = 32;

/// Mapper 153 image: [`idle_prg`] for 512 KiB, with the idle loop and vectors in the last bank
/// of both halves.
fn wram_console() -> Nes {
    let mut prg = vec![0xEA; WRAM_PRG_BANKS * 0x4000];
    for b in 0..WRAM_PRG_BANKS {
        prg[b * 0x4000] = b as u8;
    }
    for last in [15 * 0x4000, 31 * 0x4000] {
        prg[last + 1..last + 4].copy_from_slice(&[0x4C, 0x01, 0xC0]); // $C001: JMP $C001
        prg[last + 0x3FFA..last + 0x4000].copy_from_slice(&[0x01, 0xC0, 0x01, 0xC0, 0x01, 0xC0]);
    }
    Nes::new(&Cartridge::from_bytes(&image(Board::Wram, &prg)).unwrap()).unwrap()
}

#[test]
fn mapper_153_switches_the_half_of_prg_rom_with_x0() {
    let mut nes = wram_console();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (153, "Bandai LZ93D50 (WRAM)"));
    assert_eq!(prg_windows(&nes), [0, 15], "power-on: bank 0, then the last bank of the first half");
    write(&mut nes, 0x8008, 3);
    assert_eq!(prg_windows(&nes), [3, 15]);
    // Bit 0 of $x0 is PRG A18, for both windows; the other bits do nothing.
    write(&mut nes, 0x8000, 0xFF);
    assert_eq!(prg_windows(&nes), [19, 31]);
    assert_eq!(nes.bus.read_access(0xC000), 31, "fastmem view follows the switch");
    write(&mut nes, 0x8008, 0x1E);
    assert_eq!(prg_windows(&nes), [30, 31], "four bits of $x8 select the bank in the half");
    write(&mut nes, 0xFFF0, 0xFE);
    assert_eq!(prg_windows(&nes), [14, 15], "the registers repeat every 16 bytes");
    // $x1-$x7 do not reach PRG A18 here, nor the PPU: the CHR-RAM is not banked.
    for r in 1..8 {
        write(&mut nes, 0x8000 + r, 1);
    }
    assert_eq!(prg_windows(&nes), [14, 15]);
    for addr in [0x8000u16, 0x8003, 0x8007, 0xBFF4] {
        assert!(!nes.bus.mapper.write_reaches_ppu(addr, 1), "${addr:04X}");
    }
    assert!(nes.bus.mapper.write_reaches_ppu(0x8009, 1));
    for w in 0..8u16 {
        nes.bus.mapper.ppu_write(w * 0x400, 0x40 + w as u8);
    }
    assert_eq!(chr_windows(&nes), [0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47]);
    let view = nes.bus.mapper.chr_view();
    for addr in 0..0x2000u16 {
        assert_eq!(view.read(addr), nes.bus.mapper.ppu_peek(addr), "${addr:04X}");
    }
    // The registers are at $8000-$FFFF only; the IRQ counter is latched.
    write(&mut nes, 0x6008, 5);
    write(&mut nes, 0x6000, 1);
    assert_eq!(prg_windows(&nes), [14, 15]);
    write(&mut nes, 0x800B, 10);
    write(&mut nes, 0x800A, 1);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(12));
    write(&mut nes, 0x8009, 1);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
}

#[test]
fn mapper_153_wram_follows_bit_5_of_xd() {
    let mut nes = wram_console();
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0x2000);
    // Disabled at power-on: open bus, writes ignored. The chip drives no bit of the reads.
    nes.bus.open_bus = 0xA5;
    assert_eq!(nes.bus.read_access(0x6000), 0xA5);
    write(&mut nes, 0x6000, 0x12);
    write(&mut nes, 0x800D, 0xDF);
    nes.bus.open_bus = 0xFF;
    assert_eq!(nes.bus.read_access(0x7FFF), 0xFF, "bit 5 clear: still disabled");
    write(&mut nes, 0xC00D, 0x20);
    assert_eq!(nes.bus.read_access(0x6000), 0xFF, "the write while disabled did not reach the RAM");
    write(&mut nes, 0x6000, 0x12);
    write(&mut nes, 0x7FFF, 0x34);
    assert_eq!((nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)), (0x12, 0x34));
    // Disabled again, the RAM keeps its contents (and the debugger sees them).
    write(&mut nes, 0x800D, 0);
    nes.bus.open_bus = 0x5A;
    assert_eq!(nes.bus.read_access(0x6000), 0x5A);
    assert_eq!(nes.bus.peek(0x7FFF), 0x34);
    assert!(board(&nes).eeprom().is_none());

    // The WRAM is the battery data, all $FF on a new cartridge; a power cycle keeps it and
    // disables the RAM.
    let mut expected = vec![0xFF; 0x2000];
    [expected[0], expected[0x1FFF]] = [0x12, 0x34];
    assert_eq!(nes.battery_ram(), expected);
    write(&mut nes, 0x800D, 0x20);
    nes.power_on();
    assert_eq!(nes.battery_ram(), expected, "power cycle");
    assert_eq!(board(&nes).wram_enabled(), Some(false));
    nes.bus.open_bus = 0x5A;
    assert_eq!(nes.bus.read_access(0x6000), 0x5A);
    nes.load_battery_ram(&[0x77; 0x3000]);
    assert_eq!(nes.battery_ram(), vec![0x77; 0x2000], "bytes past the WRAM are ignored");
}

#[test]
fn mapper_153_save_states() {
    let mut nes = wram_console();
    write(&mut nes, 0x800D, 0x20);
    write(&mut nes, 0x8000, 1);
    write(&mut nes, 0x8008, 6);
    write(&mut nes, 0x6123, 0x99);
    let state = nes.save_state();
    let MapperSnapshot::BandaiWram { wram_enabled: true, chr_ram: Some(_), .. } = nes.bus.mapper.snapshot() else {
        panic!("{:?}", nes.bus.mapper.snapshot());
    };
    write(&mut nes, 0x800D, 0);
    write(&mut nes, 0x8000, 0);
    write(&mut nes, 0x6123, 0);
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [22, 31]);
    assert_eq!(nes.bus.read_access(0x6123), 0x99, "enabled, with its contents");
    // A mapper 16 board's state does not load into mapper 153, nor the reverse.
    let mut lz93d50 = Mapper::new(&Cartridge::from_bytes(&image(Board::Ines, &idle_prg())).unwrap()).unwrap();
    assert!(nes.bus.mapper.restore(&lz93d50.snapshot()).is_err());
    assert!(lz93d50.restore(&nes.bus.mapper.snapshot()).is_err());
}

#[test]
fn mapper_153_headers() {
    let base = image(Board::Wram, &vec![0; WRAM_PRG_BANKS * 0x4000]);
    let cart = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut img = base.clone();
        edit(&mut img);
        Nes::new(&Cartridge::from_bytes(&img).unwrap())
    };
    assert!(cart(&|_| ()).is_ok());
    // NES 2.0 gives the WRAM as 8 KiB of PRG-NVRAM.
    for nvram in [0x00u8, 0x60, 0x80, 0x07, 0x77] {
        assert!(cart(&|img| img[10] = nvram).is_err(), "PRG-RAM {nvram:02X}");
    }
    // iNES 1.0 headers do not give the size; the WRAM is battery data with the battery flag.
    for (flags6, battery) in [(0x93u8, 0x2000), (0x91, 0)] {
        let nes = cart(&|img| {
            [img[6], img[7], img[10], img[11]] = [flags6, 0x90, 0, 0];
            img[8] = 4;
        })
        .unwrap();
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0x2000, "iNES {flags6:02X}");
        assert_eq!(nes.battery_ram().len(), battery, "iNES {flags6:02X}");
    }
    // At most 512 KiB of PRG-ROM; 8 KiB of CHR memory.
    assert!(
        cart(&|img| {
            img[4] = 64;
            img.extend(vec![0; 0x80000]);
        })
        .is_err()
    );
    assert!(cart(&|img| img[11] = 0x08).is_err(), "16 KiB of CHR-RAM");
}

// ---------------------------------------------------------------------- mapper 157

#[test]
fn mapper_157_is_the_lz93d50_with_unbanked_chr_ram() {
    let mut nes = console(Board::Datach { x24c01: false });
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (157, "Bandai Datach"));
    // The LZ93D50's registers: at $8000-$FFFF only, with the latched counter.
    write(&mut nes, 0x7FF8, 1);
    write(&mut nes, 0xC008, 2);
    assert_eq!(prg_windows(&nes), [2, 7]);
    write(&mut nes, 0x8009, 1);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    write(&mut nes, 0x800B, 10);
    write(&mut nes, 0x800A, 1);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(12));
    // 8 KiB of CHR-RAM, which $x0-$x7 do not bank.
    let tile = |addr: u16| (addr >> 4) as u8 ^ addr as u8;
    for addr in 0..0x2000u16 {
        nes.bus.mapper.ppu_write(addr, tile(addr));
    }
    for r in 0..8u16 {
        write(&mut nes, 0x8000 + r, 0x35 + r as u8);
        assert!(!nes.bus.mapper.write_reaches_ppu(0x8000 + r, 0x35), "${r:X}: no CHR bank");
    }
    assert!(nes.bus.mapper.write_reaches_ppu(0x8009, 1), "the mirroring does");
    let view = nes.bus.mapper.chr_view();
    for addr in 0..0x2000u16 {
        assert_eq!((nes.bus.mapper.ppu_peek(addr), view.read(addr)), (tile(addr), tile(addr)), "${addr:04X}");
    }
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
    assert_eq!(nes.battery_ram(), vec![0xFF; 256], "the base unit's 24C02");
    // Bit 4: SDA released; bit 3: no card, dark; the rest is open bus.
    nes.bus.open_bus = 0xFF;
    assert_eq!(nes.bus.read_access(0x6000), 0xF7);
}

#[test]
fn datach_eeproms_share_sda_and_the_save_file() {
    let mut nes = console(Board::Datach { x24c01: true });
    assert_eq!(nes.battery_ram(), vec![0xFF; 256 + 128], "the 24C02, then the X24C01");
    // The X24C01, clocked by bit 3 of $8000-$8003, as Battle Rush writes it: while it
    // acknowledges, bit 4 reads its SDA, the idle 24C02 releasing the line.
    let mut m = Master::cart(&mut nes);
    m.start();
    assert!(m.send_lsb_first(0x05) && m.send_lsb_first(0x42), "the X24C01 acknowledges");
    m.stop();
    // The 24C02, clocked by bit 5 of $800D: the X24C01 does not see its traffic.
    let mut m = Master::new(&mut nes, 0x800D);
    m.start();
    assert!(m.send(0xA0) && m.send(0x05) && m.send(0x24), "the 24C02 acknowledges");
    m.stop();
    let mut expected = vec![0xFF; 384];
    [expected[0x05], expected[256 + 0x05]] = [0x24, 0x42];
    assert_eq!(nes.battery_ram(), expected);

    // Each answers its own reads.
    let mut m = Master::cart(&mut nes);
    m.start();
    assert!(m.send_lsb_first(0x80 | 0x05));
    assert_eq!(m.receive_lsb_first(false), 0x42);
    m.stop();
    let mut m = Master::new(&mut nes, 0x800D);
    m.start();
    assert!(m.send(0xA0) && m.send(0x05));
    m.start();
    assert!(m.send(0xA1));
    assert_eq!(m.receive(false), 0x24);
    m.stop();

    // Both come back from the save file, and the 24C02 alone on games without the X24C01.
    let mut data = vec![0x11; 256];
    data.extend([0x22; 128]);
    nes.load_battery_ram(&data);
    assert_eq!(nes.battery_ram(), data);
    let mut lone = console(Board::Datach { x24c01: false });
    lone.load_battery_ram(&data);
    assert_eq!(lone.battery_ram(), vec![0x11; 256]);
}

#[test]
fn datach_eeproms_pull_sda_low_together() {
    let mut nes = console(Board::Datach { x24c01: true });
    // The X24C01 acknowledges its address byte and holds SDA low through the ninth clock.
    let mut m = Master::cart(&mut nes);
    m.start();
    for _ in 0..8 {
        m.clock(true, false);
    }
    m.lines(false, true, true);
    m.lines(true, true, true);
    assert_eq!(m.nes.bus.read_access(0x6000) & 0x10, 0, "the X24C01 pulls SDA low");
    // The 24C02, on its own SCL, drives nothing meanwhile; when it pulls SDA low and the
    // X24C01 lets go, bit 4 is still low.
    m.lines(false, true, true);
    m.stop();
    assert_ne!(m.nes.bus.read_access(0x6000) & 0x10, 0, "both release SDA");
    let mut m = Master::new(&mut nes, 0x800D);
    m.start();
    for i in (0..8).rev() {
        m.clock(0xA0u8 >> i & 1 != 0, false);
    }
    m.lines(false, true, true);
    m.lines(true, true, true);
    assert_eq!(m.nes.bus.read_access(0x6000) & 0x10, 0, "the 24C02 acknowledges");
}

#[test]
fn barcode_reader_answers_in_bit_3() {
    let mut nes = console(Board::Datach { x24c01: false });
    let light = |nes: &mut Nes| nes.bus.read_access(0x6000) & 0x08 != 0;
    assert!(!light(&mut nes), "no card: dark");
    let swipe = nes.swipe_barcode("7351353").unwrap();
    assert_eq!((swipe.code.as_str(), swipe.start), ("73513537", nes.cycles()));
    // The level of every cycle, as runs of light and dark.
    let (module, margin) = (MODULE_CYCLES, MARGIN_MODULES as u64);
    let mut runs: Vec<(bool, u64)> = Vec::new();
    for _ in 0..(2 * margin + 67 + 4) * module {
        let l = light(&mut nes);
        match runs.last_mut() {
            Some((level, n)) if *level == l => *n += 1,
            _ => runs.push((l, 1)),
        }
        nes.bus.end_cycle();
    }
    // The margin, the start guard (bar, space, bar) and the 7 of 73513537 (L: 0111011), in
    // modules; a read sees the level at the end of its cycle.
    let modules: Vec<(bool, u64)> = runs[..7].iter().map(|&(l, n)| (l, n.div_ceil(module))).collect();
    assert_eq!(modules, [(true, margin), (false, 1), (true, 1), (false, 1), (true, 1), (false, 3), (true, 1)]);
    assert_eq!(runs[0].1, margin * module - 1, "the read in the swipe's first cycle sees its second");
    // EAN-8: 22 bars and 21 spaces between the margins; then dark, the card gone.
    assert_eq!(runs.len(), 1 + 43 + 1 + 1, "{runs:?}");
    let total: u64 = runs[1..44].iter().map(|r| r.1).sum();
    assert_eq!(total, 67 * module, "67 modules");
    assert_eq!(runs[44], (true, margin * module));
    assert!(!runs[45].0, "dark after the card");
    // Other boards have no reader.
    assert!(console(Board::Lz93d50 { eeprom: true }).swipe_barcode("7351353").is_err());
    assert!(nes.swipe_barcode("12345").is_err(), "not an EAN-13 or EAN-8");
}

#[test]
fn datach_save_states() {
    let mut nes = console(Board::Datach { x24c01: true });
    write(&mut nes, 0x8008, 5);
    let mut m = Master::cart(&mut nes);
    m.start();
    assert!(m.send_lsb_first(0x10) && m.send_lsb_first(0x99));
    m.stop();
    nes.swipe_barcode("4006381333931").unwrap();
    // Into the bars, which the levels below then cross.
    for _ in 0..(MARGIN_MODULES as u64 + 20) * MODULE_CYCLES {
        nes.bus.end_cycle();
    }
    let state = nes.save_state();
    let MapperSnapshot::Datach { datach, .. } = nes.bus.mapper.snapshot() else {
        panic!("{:?}", nes.bus.mapper.snapshot());
    };
    assert!(datach.cart_eeprom.is_some());
    assert_eq!(datach.swipe.map(|s| s.code).as_deref(), Some("4006381333931"));
    let levels = |nes: &mut Nes| {
        (0..40 * MODULE_CYCLES)
            .map(|_| {
                nes.bus.end_cycle();
                nes.bus.read_access(0x6000) & 0x08
            })
            .collect::<Vec<_>>()
    };
    let after = levels(&mut nes);
    assert!(after.contains(&0) && after.contains(&0x08), "bars and spaces");
    write(&mut nes, 0x8008, 0);
    nes.load_battery_ram(&[0; 384]);
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [5, 7]);
    assert_eq!(nes.battery_ram()[256 + 0x10], 0x99);
    assert!(levels(&mut nes) == after, "the swipe goes on");
    // A power cycle takes the card away and keeps the EEPROMs.
    nes.power_on();
    assert_eq!(nes.bus.mapper.barcode_reader().unwrap().swipe_state(), None);
    assert_eq!(nes.battery_ram()[256 + 0x10], 0x99);

    // Mapper 16's state does not load into the Datach, nor the reverse, nor a Datach's into
    // one with another set of EEPROMs.
    let mut lz93d50 = Mapper::new(&Cartridge::from_bytes(&image(Board::Ines, &idle_prg())).unwrap()).unwrap();
    let mut lone = console(Board::Datach { x24c01: false });
    assert!(nes.bus.mapper.restore(&lz93d50.snapshot()).is_err());
    assert!(lz93d50.restore(&nes.bus.mapper.snapshot()).is_err());
    assert!(lone.bus.mapper.restore(&nes.bus.mapper.snapshot()).is_err());
    assert!(nes.bus.mapper.restore(&lone.bus.mapper.snapshot()).is_err());
}

#[test]
fn mapper_157_headers() {
    let base = image(Board::Datach { x24c01: false }, &idle_prg());
    let cart = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut img = base.clone();
        edit(&mut img);
        Nes::new(&Cartridge::from_bytes(&img).unwrap())
    };
    assert_eq!(cart(&|_| ()).unwrap().battery_ram().len(), 256);
    assert_eq!(cart(&|img| img[10] = 0x10).unwrap().battery_ram().len(), 384, "with the X24C01");
    // NES 2.0 gives the X24C01 as 128 bytes of PRG-NVRAM, and nothing else.
    for nvram in [0x20u8, 0x70, 0x07, 0x17] {
        assert!(cart(&|img| img[10] = nvram).is_err(), "PRG-RAM {nvram:02X}");
    }
    // iNES 1.0: the battery flag stands for the X24C01.
    for (flags6, eeproms) in [(0xD3u8, 384), (0xD1, 256)] {
        let nes = cart(&|img| [img[6], img[7], img[10], img[11]] = [flags6, 0x90, 0, 0]).unwrap();
        assert_eq!(nes.battery_ram().len(), eeproms, "iNES {flags6:02X}");
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0, "iNES {flags6:02X}");
    }
    // 8 KiB of CHR memory.
    assert!(cart(&|img| img[11] = 0x08).is_err(), "16 KiB of CHR-RAM");
}
