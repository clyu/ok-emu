//! Mapper 4 (MMC3): banking, mirroring, PRG-RAM protection, save states, Game Genie patches,
//! and the A12 scanline IRQ, also as the MC-ACC (submapper 3) counts it. The IRQ forecasts
//! that let the PPU run lazily are checked against a PPU caught up at every dot. Mapper 118
//! (TxSROM): the nametables that the CHR banks select, also switched while the PPU renders.
//! Mapper 119 (TQROM): the CHR-RAM or CHR-ROM that each CHR bank selects, likewise. The MMC6
//! (submapper 1): its RAM's halves and enables, battery and save states, and its IRQ. Mappers 47
//! (NES-QJ) and 37 (PAL-ZZ): the block register, its write enable, reset and save states, and
//! blocks switched while the PPU renders.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use okfc_core::Nes;
use okfc_core::arena::{Access, Region};
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::clock::ConsoleRegion;
use okfc_core::mapper::{Mapper, MapperSnapshot, Nametable};
use okfc_core::system::{NesConfig, RomPatch};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const PRG_BANKS: usize = 8;
const CHR_BANKS: usize = 32;

/// MMC3 image: 8 KiB PRG banks starting with their bank number, 1 KiB CHR banks filled with
/// their bank number in the first byte and a pattern elsewhere. NES 2.0 when `submapper` or
/// four-screen mirroring is requested, iNES 1.0 otherwise.
fn image(prg: &[u8], submapper: u8, flags6: u8) -> Vec<u8> {
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, (CHR_BANKS / 8) as u8, 0x40 | flags6];
    img.extend_from_slice(&[0x08, submapper << 4, 0, 0x07, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    for bank in 0..CHR_BANKS {
        img.push(bank as u8);
        img.extend((1..0x400u32).map(|i| (i.wrapping_mul(37) ^ (i >> 3) ^ (bank as u32 * 11)) as u8));
    }
    img
}

fn cart(prg: &[u8], submapper: u8, flags6: u8) -> Cartridge {
    Cartridge::from_bytes(&image(prg, submapper, flags6)).unwrap()
}

/// PRG with bank markers and a reset vector pointing at an endless loop at $E000.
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

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
}

/// CHR bank visible in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|i| nes.bus.mapper.ppu_peek(i as u16 * 0x400))
}

#[test]
fn prg_banking_and_modes() {
    let mut nes = Nes::new(&cart(&idle_prg(), 0, 0)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (4, "MMC3"));
    // Power-on: R6 = 0, R7 = 1, then the two fixed banks.
    assert_eq!(prg_windows(&nes), [0, 1, 6, 7]);
    write(&mut nes, 0x8000, 6);
    write(&mut nes, 0x8001, 3);
    write(&mut nes, 0x8000, 7);
    write(&mut nes, 0x8001, 4);
    assert_eq!(prg_windows(&nes), [3, 4, 6, 7]);
    // PRG mode 1 swaps $8000 and $C000; the bank numbers wrap at the bank count.
    write(&mut nes, 0x8000, 0x46);
    write(&mut nes, 0x8001, 0x0D);
    assert_eq!(prg_windows(&nes), [6, 4, 5, 7]);
    // Registers are mirrored across each 8 KiB area (even/odd addresses).
    write(&mut nes, 0x9FFE, 0x47);
    write(&mut nes, 0x9FFF, 2);
    assert_eq!(prg_windows(&nes), [6, 2, 5, 7]);
    assert_eq!(nes.bus.read_access(0xA000), 2, "fastmem view follows the switch");
}

#[test]
fn chr_banking_and_inversion() {
    let mut nes = Nes::new(&cart(&idle_prg(), 0, 0)).unwrap();
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
    for (r, v) in [9u8, 20, 11, 12, 13, 31].into_iter().enumerate() {
        write(&mut nes, 0x8000, r as u8);
        write(&mut nes, 0x8001, v);
    }
    // R0/R1 select 2 KiB banks (low bit ignored).
    assert_eq!(chr_windows(&nes), [8, 9, 20, 21, 11, 12, 13, 31]);
    write(&mut nes, 0x8000, 0x80);
    assert_eq!(chr_windows(&nes), [11, 12, 13, 31, 8, 9, 20, 21]);
    // Banks wrap at the CHR size.
    write(&mut nes, 0x8000, 0x82);
    write(&mut nes, 0x8001, CHR_BANKS as u8 + 3);
    assert_eq!(chr_windows(&nes)[0], 3);
    // Raw CHR offsets ignore banking.
    assert_eq!(nes.bus.mapper.chr_peek(17 * 0x400), 17);
}

#[test]
fn chr_view_follows_the_banks() {
    let mut nes = Nes::new(&cart(&idle_prg(), 0, 0)).unwrap();
    for (select, banks) in [(0x00, [0u8, 2, 4, 5, 6, 7]), (0x80, [6, 30, 1, 9, 17, 31]), (0x00, [33, 7, 40, 3, 2, 1])] {
        for (r, &b) in banks.iter().enumerate() {
            write(&mut nes, 0x8000, select | r as u8);
            write(&mut nes, 0x8001, b);
        }
        let view = nes.bus.mapper.chr_view();
        for addr in 0..0x2000u16 {
            assert_eq!(view.read(addr), nes.bus.mapper.ppu_peek(addr), "select {select:02X}, ${addr:04X}");
        }
    }
}

#[test]
fn mirroring_register_and_four_screen() {
    let mut nes = Nes::new(&cart(&idle_prg(), 0, 0x01)).unwrap();
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    write(&mut nes, 0xA000, 1);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    write(&mut nes, 0xBFFE, 0);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);

    let mut four = Nes::new(&cart(&idle_prg(), 0, 0x08)).unwrap();
    write(&mut four, 0xA000, 1);
    assert_eq!(four.bus.mapper.mirroring(), Mirroring::FourScreen);
}

#[test]
fn prg_ram_enable_and_write_protect() {
    let mut nes = Nes::new(&cart(&idle_prg(), 0, 0)).unwrap();
    assert_eq!(nes.bus.arena.access(0x6000), Access::ReadWrite);
    write(&mut nes, 0x6123, 0x55);
    assert_eq!(nes.bus.read_access(0x6123), 0x55);
    // Write-protected: reads work, writes are dropped.
    write(&mut nes, 0xA001, 0xC0);
    assert_eq!(nes.bus.arena.access(0x6000), Access::Read);
    write(&mut nes, 0x6123, 0x66);
    assert_eq!(nes.bus.read_access(0x6123), 0x55);
    // Disabled: open bus for the CPU, contents kept (and visible to the debugger).
    write(&mut nes, 0xA001, 0x00);
    assert_eq!(nes.bus.arena.access(0x7FFF), Access::None);
    nes.bus.open_bus = 0x5A;
    assert_eq!(nes.bus.read_access(0x6123), 0x5A);
    assert_eq!(nes.bus.peek(0x6123), 0x55);
    write(&mut nes, 0xA001, 0x80);
    write(&mut nes, 0x6123, 0x77);
    assert_eq!(nes.bus.read_access(0x6123), 0x77);
}

#[test]
fn unsupported_submappers_are_rejected() {
    assert!(Mapper::new(&cart(&idle_prg(), 5, 0)).is_err());
    for (sub, name) in [(1, "MMC6"), (3, "MC-ACC"), (4, "MMC3")] {
        assert_eq!(Mapper::new(&cart(&idle_prg(), sub, 0)).unwrap().name(), name, "submapper {sub}");
    }
}

#[test]
fn save_state_restores_banks_and_irq_state() {
    for sub in [0, 3] {
        let mut nes = Nes::new(&cart(&idle_prg(), sub, 0)).unwrap();
        for (addr, v) in [(0x8000, 0x46), (0x8001, 3), (0x8000, 0xC2), (0x8001, 25), (0xA000, 1), (0xC000, 9)] {
            write(&mut nes, addr, v);
        }
        write(&mut nes, 0xC001, 0);
        write(&mut nes, 0xE001, 0);
        // Three A12 pulses: the MC-ACC's prescaler holds 3.
        for dot in 0..3 {
            nes.bus.mapper.ppu_a12(true, 100 + 2 * dot);
            nes.bus.mapper.ppu_a12(false, 101 + 2 * dot);
        }
        let state = nes.save_state();
        let snap = nes.bus.mapper.snapshot();
        let (prg, chr) = (prg_windows(&nes), chr_windows(&nes));
        for (addr, v) in [(0x8000, 0x06), (0x8001, 5), (0x8000, 0x02), (0x8001, 1), (0xA000, 0), (0xC001, 0)] {
            write(&mut nes, addr, v);
        }
        assert_ne!(prg_windows(&nes), prg);
        nes.load_state(&state).unwrap();
        assert_eq!(nes.bus.mapper.snapshot(), snap, "submapper {sub}");
        let Mapper::Mmc3(board) = &nes.bus.mapper else { panic!() };
        assert_eq!(board.prescaler(), (sub == 3).then_some(3), "submapper {sub}");
        assert_eq!((prg_windows(&nes), chr_windows(&nes)), (prg, chr));
        assert_eq!(nes.bus.read_access(0xC000), 3, "fastmem view rebuilt");
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    }
    // The MMC3 and the MC-ACC do not take each other's states.
    let mut mmc3 = Mapper::new(&cart(&idle_prg(), 0, 0)).unwrap();
    let mut acc = Mapper::new(&cart(&idle_prg(), 3, 0)).unwrap();
    let (mmc3_snap, acc_snap) = (mmc3.snapshot(), acc.snapshot());
    assert!(matches!(acc_snap, MapperSnapshot::McAcc { .. }), "{acc_snap:?}");
    assert!(mmc3.restore(&acc_snap).is_err() && acc.restore(&mmc3_snap).is_err());
}

#[test]
fn power_on_resets_the_registers() {
    let mut nes = Nes::new(&cart(&idle_prg(), 0, 0)).unwrap();
    for (addr, v) in [(0x8000, 0x46), (0x8001, 3), (0xA001, 0), (0xE001, 0)] {
        write(&mut nes, addr, v);
    }
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 1, 6, 7]);
    assert_eq!(nes.bus.arena.access(0x6000), Access::ReadWrite);
    assert!(nes.bus.mapper.a12_forecast().is_none(), "IRQ disabled again");
}

#[test]
fn game_genie_patch_follows_bank_switches() {
    let mut nes = Nes::new(&cart(&idle_prg(), 0, 0)).unwrap();
    nes.set_rom_patches(vec![RomPatch { addr: 0xA000, value: 0xEE, compare: Some(3) }]).unwrap();
    for (bank, expected) in [(3u8, 0xEE), (4, 4), (3, 0xEE)] {
        write(&mut nes, 0x8000, 7);
        write(&mut nes, 0x8001, bank);
        assert_eq!(nes.bus.read_access(0xA000), expected, "bank {bank}");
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

    /// JMP/JSR to `label`.
    fn jump(&mut self, opcode: u8, label: &'static str) -> &mut Self {
        self.fixups.push((self.code.len() + 1, label, false));
        self.op(&[opcode, 0, 0])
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
const STA_ABS: u8 = 0x8D;
const BIT_ABS: u8 = 0x2C;
const AND_IMM: u8 = 0x29;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler turns rendering off for a few dozen dots.
    pub const RENDER_BLIP: u8 = 0x01;
    /// The NMI handler writes a palette entry through $2006/$2007 (moves A12 in vblank).
    pub const PALETTE: u8 = 0x02;
    /// The IRQ handler switches the CHR bank at $1000 (makes the picture depend on the IRQ
    /// timing).
    pub const CHR: u8 = 0x04;
    /// The main loop switches PRG banks and reads from them.
    pub const PRG: u8 = 0x08;
    /// The main loop writes $C001 (requests reloads, and restarts the MC-ACC's prescaler at
    /// any dot of a line).
    pub const RELOAD: u8 = 0x10;
}

/// A program for `submapper` that renders with `ctrl`/`mask`, reloads the IRQ counter with
/// `latch` every vblank, and acknowledges and re-enables the IRQ in its handler (counting IRQs
/// at $12). Returns the image and the IRQ handler address.
fn irq_program(submapper: u8, ctrl: u8, mask: u8, latch: u8, flags: u8) -> (Vec<u8>, u16) {
    const CFG: u16 = 0xFFF0; // ctrl, mask, latch, flags
    let mut a = Asm::new(0xE000);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.op(&[LDA_IMM, 0x40]).abs(STA_ABS, 0x4017); // no APU frame IRQ
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("copy").abs(0xBD, 0xFE00).abs(0x9D, 0x0200).op(&[0xE8]).branch(BNE, "copy"); // OAM table
    a.op(&[LDA_IMM, 0x80]).abs(STA_ABS, 0xA001);
    a.abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0xC000).abs(STA_ABS, 0xC001).abs(STA_ABS, 0xE001);
    a.abs(LDA_ABS, CFG).op(&[0x09, 0x80]).abs(STA_ABS, 0x2000); // ORA #$80: NMI on
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI
    a.label("main").op(&[0xE6, 0x10]); // INC $10
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::RELOAD]).branch(BEQ, "no_reload");
    a.abs(STA_ABS, 0xC001);
    a.label("no_reload").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PRG]).branch(BEQ, "main");
    a.op(&[LDA_IMM, 6]).abs(STA_ABS, 0x8000);
    a.op(&[0xA5, 0x10, AND_IMM, 3]).abs(STA_ABS, 0x8001); // LDA $10 AND #3
    a.abs(LDA_ABS, 0x8000).abs(STA_ABS, 0x6000);
    a.jump(JMP, "main");

    a.label("nmi").op(&[0x48, 0xE6, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PALETTE]).branch(BEQ, "no_palette");
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0x00]).abs(STA_ABS, 0x2006);
    a.op(&[0xA5, 0x11]).abs(STA_ABS, 0x2007); // LDA $11
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0x00]).abs(STA_ABS, 0x2006);
    a.label("no_palette").op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.abs(LDA_ABS, CFG).op(&[0x09, 0x80]).abs(STA_ABS, 0x2000);
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x2001);
    a.abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0xC000).abs(STA_ABS, 0xC001).abs(STA_ABS, 0xE001);
    a.op(&[0x68, 0x40]); // PLA RTI

    a.label("irq").op(&[0x48]).abs(STA_ABS, 0xE000).abs(STA_ABS, 0xE001).op(&[0xE6, 0x12]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::CHR]).branch(BEQ, "no_chr");
    a.op(&[LDA_IMM, 2]).abs(STA_ABS, 0x8000).op(&[0xA5, 0x12]).abs(STA_ABS, 0x8001);
    a.label("no_chr").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::RENDER_BLIP]).branch(BEQ, "done");
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2001).op(&[0xEA; 6]);
    a.abs(LDA_ABS, CFG + 1).abs(STA_ABS, 0x2001);
    a.label("done").op(&[0x68, 0x40]);
    let (code, labels) = a.finish();

    let mut prg = idle_prg();
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    // Sprites at $FE00: tiles of both parities (8x16 sprites mix the pattern tables).
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8 | if i & 4 != 0 { 0x40 } else { 0 }, (i * 13) as u8];
        prg[last + 0x1E00 + i * 4..][..4].copy_from_slice(&s);
    }
    prg[last + 0x1FF0..][..4].copy_from_slice(&[ctrl, mask, latch, flags]);
    let vectors = [labels["nmi"], labels["reset"], labels["irq"]];
    for (i, v) in vectors.iter().enumerate() {
        prg[last + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    (image(&prg, submapper, 0), labels["irq"])
}

/// Run until the IRQ handler is entered in frame `frame` or later; returns (scanline, dot) of
/// the PPU at that moment.
fn first_irq_after(nes: &mut Nes, irq: u16, frame: u64) -> (u16, u16) {
    while nes.frame_count() < frame {
        nes.step();
    }
    for _ in 0..200_000 {
        nes.step();
        if nes.cpu.pc == irq {
            nes.bus.sync_ppu();
            return (nes.bus.ppu.scanline, nes.bus.ppu.dot);
        }
    }
    panic!("no IRQ");
}

#[test]
fn irq_fires_on_the_expected_scanline() {
    // Background from $0000, sprites from $1000: the counter is clocked at dot 261 of every
    // rendered line, the pre-render line included. Reloaded with N in vblank, the IRQ comes at
    // dot 261 of line N-1 and the CPU enters the handler 7+ cycles later.
    let (img, irq) = irq_program(0, 0x08, 0x1E, 20, 0);
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    let (line, dot) = first_irq_after(&mut nes, irq, 3);
    assert_eq!(line, 19);
    assert!((261 + 21..261 + 21 + 3 * 8).contains(&dot), "dot {dot}");

    // Background from $1000, sprites from $0000: clocked at dot 325, plus once more at dot 5 of
    // the pre-render line (A12 was low through vblank), so the IRQ comes one line earlier.
    let (img, irq) = irq_program(0, 0x10, 0x1E, 20, 0);
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    let (line, dot) = first_irq_after(&mut nes, irq, 3);
    let since = (u32::from(line) * 341 + u32::from(dot)) - (18 * 341 + 325);
    assert!((21..21 + 3 * 8).contains(&since), "line {line} dot {dot}");

    // Latch 0: an IRQ on every line, on the MC-ACC and the MMC6 too; latch 1: on every other
    // line. These are the counts that a test on an MC-ACC cartridge found (241 and about 120).
    for (sub, latch, irqs) in [(0, 0, 241), (3, 0, 241), (1, 0, 241), (0, 1, 120), (3, 1, 120)] {
        let (img, _) = irq_program(sub, 0x08, 0x1E, latch, 0);
        let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
        while nes.frame_count() < 4 {
            nes.step();
        }
        let before = nes.bus.peek(0x12);
        nes.run_frame();
        let counted = nes.bus.peek(0x12).wrapping_sub(before);
        assert!((irqs..=irqs + 1).contains(&counted), "submapper {sub}, latch {latch}: {counted} IRQs");
    }
}

/// The PPU dot at which the board raises its IRQ, for a counter reloaded with `latch` at the
/// start of a frame that renders with background tiles from $0000 and sprites from $1000;
/// checked against the forecast the console schedules the IRQ by.
fn irq_dot(submapper: u8, latch: u8) -> (u16, u16) {
    let mut nes = Nes::new(&cart(&idle_prg(), submapper, 0)).unwrap();
    let mut ppu = okfc_core::ppu::Ppu::new(&ConsoleRegion::Ntsc.params());
    let div = ConsoleRegion::Ntsc.params().ppu_divider;
    // Two frames with rendering off, then the IRQ armed at the start of the pre-render line.
    while ppu.frame < 2 || ppu.scanline != 261 {
        ppu.run_until(ppu.master + div, &mut nes.bus.mapper);
    }
    (ppu.ctrl, ppu.mask) = (0x08, 0x1E);
    for (addr, value) in [(0xC000, latch), (0xC001, 0), (0xE001, 0)] {
        write(&mut nes, addr, value);
    }
    let forecast = nes.bus.mapper.a12_forecast().unwrap();
    let due = ppu.a12_irq_time(&forecast, u64::MAX).unwrap();
    while !nes.bus.mapper.irq_line() {
        assert!(ppu.master < due, "submapper {submapper}: no IRQ by the forecast");
        ppu.run_until(ppu.master + div, &mut nes.bus.mapper);
    }
    assert_eq!(ppu.master, due, "submapper {submapper}: forecast");
    (ppu.scanline, ppu.dot)
}

/// The MMC3 clocks the counter at the rise of A12 for the first sprite pattern fetch, the
/// MC-ACC at its fall, 4 dots later (it counts every fall, and a $C001 write makes the next
/// fall clock the counter); both on the pre-render line and every rendered line.
#[test]
fn mc_acc_irq_comes_four_dots_after_the_mmc3s() {
    for latch in [0, 1, 20, 200] {
        let mmc3 = irq_dot(0, latch);
        let line = if latch == 0 { 261 } else { u16::from(latch) - 1 };
        assert_eq!(mmc3, (line, 262), "latch {latch}");
        assert_eq!(irq_dot(3, latch), (line, 266), "latch {latch}");
    }
}

/// A12 changes reported to the board one by one.
fn pulse(nes: &mut Nes, dot: &mut u64, low_dots: u64) {
    *dot += low_dots;
    nes.bus.mapper.ppu_a12(true, *dot);
    *dot += 4;
    nes.bus.mapper.ppu_a12(false, *dot);
}

/// The MC-ACC counts every pulse of A12, however short the low time before it, and clocks
/// the counter at the first fall after a $C001 write and then at every eighth; the MMC3's
/// filter ignores pulses after short low times.
#[test]
fn mc_acc_prescaler_counts_every_fall() {
    let mut nes = Nes::new(&cart(&idle_prg(), 3, 0)).unwrap();
    let mut dot = 1000;
    for (addr, value) in [(0xC000, 2), (0xC001, 0), (0xE001, 0)] {
        write(&mut nes, addr, value);
    }
    let counter = |nes: &Nes| {
        let Mapper::Mmc3(board) = &nes.bus.mapper else { panic!() };
        (board.state().irq_counter, board.prescaler().unwrap())
    };
    // The rise does nothing, the fall reloads the counter.
    nes.bus.mapper.ppu_a12(true, dot);
    assert_eq!(counter(&nes), (0, 0));
    nes.bus.mapper.ppu_a12(false, dot + 4);
    assert_eq!(counter(&nes), (2, 1));
    dot += 4;
    // Pulses one dot apart: seven do nothing, the eighth decrements.
    for n in 1..8 {
        pulse(&mut nes, &mut dot, 1);
        assert_eq!(counter(&nes), (2, (n + 1) & 7), "pulse {n}");
    }
    pulse(&mut nes, &mut dot, 1);
    assert_eq!(counter(&nes), (1, 1));
    for _ in 0..7 {
        pulse(&mut nes, &mut dot, 1);
    }
    assert!(!nes.bus.mapper.irq_line());
    // The forecast counts falls: the next one clocks the counter to 0, and the IRQ asserts at
    // the fall, not at the rise before it.
    assert_eq!(nes.bus.mapper.a12_forecast().map(|f| (f.falls, f.clocks)), Some((true, 1)));
    nes.bus.mapper.ppu_a12(true, dot + 1);
    assert!(!nes.bus.mapper.irq_line());
    nes.bus.mapper.ppu_a12(false, dot + 5);
    assert!(nes.bus.mapper.irq_line());
    dot += 5;
    // $C001 restarts the prescaler: three pulses in, the next fall reloads the counter.
    write(&mut nes, 0xE000, 0);
    for _ in 0..3 {
        pulse(&mut nes, &mut dot, 20);
    }
    assert_eq!(counter(&nes), (0, 4));
    assert_eq!(nes.bus.mapper.a12_forecast(), None, "IRQ disabled");
    // Falls until the IRQ: the fifth reloads the counter with 2, and two clocks later 0.
    write(&mut nes, 0xE001, 0);
    assert_eq!(nes.bus.mapper.a12_forecast().map(|f| f.clocks), Some(5 + 8 * 2));
    write(&mut nes, 0xC001, 0);
    assert_eq!(nes.bus.mapper.a12_forecast().map(|f| f.clocks), Some(1 + 8 * 2));
    pulse(&mut nes, &mut dot, 20);
    assert_eq!(counter(&nes), (2, 1));

    // The same pulses one dot apart clock the MMC3 once: only the first follows a long low.
    let mut nes = Nes::new(&cart(&idle_prg(), 0, 0)).unwrap();
    for (addr, value) in [(0xC000, 2), (0xC001, 0), (0xE001, 0)] {
        write(&mut nes, addr, value);
    }
    let mut dot = 1000;
    for _ in 0..24 {
        pulse(&mut nes, &mut dot, 1);
    }
    let Mapper::Mmc3(board) = &nes.bus.mapper else { panic!() };
    assert_eq!((board.state().irq_counter, board.prescaler()), (2, None));
}

/// Everything the program can observe, plus the picture.
fn observable(nes: &Nes) -> (Vec<u8>, Vec<u8>, Vec<u16>, String, u64) {
    let c = &nes.cpu;
    let regs = vec![c.a, c.x, c.y, c.s, c.p, c.pc as u8, (c.pc >> 8) as u8];
    let mut ram = nes.bus.arena.region_dump(Region::Ram);
    ram.extend(nes.bus.arena.region_dump(Region::PrgRam));
    (regs, ram, nes.frame_buffer().to_vec(), format!("{:?}", nes.bus.mapper.snapshot()), nes.cycles())
}

/// Run `cart` with the PPU forecasting mapper IRQs and with the PPU caught up at every dot;
/// both must behave identically.
fn compare_with_lockstep(cart: &Cartridge, region: Option<ConsoleRegion>, frames: u64, what: &str) {
    let config = NesConfig { region, ..NesConfig::default() };
    let mut fast = Nes::with_config(cart, config).unwrap();
    let mut slow = Nes::with_config(cart, config).unwrap();
    slow.bus.set_ppu_lockstep(true);
    for frame in 0..frames {
        fast.run_frame();
        slow.run_frame();
        let (a, b) = (observable(&fast), observable(&slow));
        assert!(a.4 == b.4 && a.0 == b.0, "{what}: frame {frame}: CPU differs");
        assert!(a.1 == b.1, "{what}: frame {frame}: RAM differs");
        assert!(a.3 == b.3, "{what}: frame {frame}: mapper differs\n{}\n{}", a.3, b.3);
        assert!(a.2 == b.2, "{what}: frame {frame}: pixels differ");
    }
}

#[test]
fn irq_forecasts_match_a_lockstep_ppu() {
    use flag::*;
    let variants: &[(&str, u8, u8, u8, u8)] = &[
        ("bg $0000, sprites $1000", 0x08, 0x1E, 20, CHR | PALETTE),
        ("bg $1000, sprites $0000", 0x10, 0x1E, 20, CHR | PALETTE),
        ("8x16 sprites, bg $0000", 0x20, 0x1E, 10, CHR | PALETTE),
        ("8x16 sprites, bg $1000", 0x30, 0x1E, 7, CHR),
        ("IRQ every line", 0x08, 0x1E, 0, CHR),
        ("rendering blips", 0x08, 0x1E, 30, RENDER_BLIP | CHR | PALETTE),
        ("8x16 with rendering blips", 0x20, 0x1E, 3, RENDER_BLIP | CHR),
        ("both tables at $1000", 0x18, 0x1E, 5, CHR),
        ("clocked by palette writes only", 0x00, 0x1E, 3, PALETTE | PRG),
        ("background only", 0x08, 0x0A, 50, CHR | PRG),
        ("reloads from the main loop", 0x08, 0x1E, 0, RELOAD | CHR),
        ("reloads with rendering blips", 0x08, 0x1E, 1, RELOAD | RENDER_BLIP | CHR | PALETTE),
        ("8x16 sprites, reloads", 0x20, 0x1E, 0, RELOAD | CHR),
    ];
    // Submapper 3: the MC-ACC.
    for sub in [0, 3] {
        let mut irqs = 0;
        for &(what, ctrl, mask, latch, flags) in variants {
            let (img, _) = irq_program(sub, ctrl, mask, latch, flags);
            let cart = Cartridge::from_bytes(&img).unwrap();
            compare_with_lockstep(&cart, None, 12, &format!("submapper {sub}, {what}"));
            let mut nes = Nes::new(&cart).unwrap();
            for _ in 0..12 {
                nes.run_frame();
            }
            irqs += u32::from(nes.bus.peek(0x12));
        }
        assert!(irqs > 1000, "submapper {sub}: the programs should take IRQs ({irqs})");
        let (img, _) = irq_program(sub, 0x08, 0x1E, 20, flag::CHR | flag::PALETTE);
        let what = format!("submapper {sub}, PAL");
        compare_with_lockstep(&Cartridge::from_bytes(&img).unwrap(), Some(ConsoleRegion::Pal), 12, &what);
    }
}

fn external_mmc3_roms() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::from(format!("{ROOT}/tests/roms/external"))];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("nes"))
                && Cartridge::load(&p).is_ok_and(|c| c.header.mapper == 4)
            {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn external_roms_match_a_lockstep_ppu() {
    let roms = external_mmc3_roms();
    if roms.is_empty() {
        eprintln!("skipping: run scripts/fetch-test-roms.sh to enable");
        return;
    }
    for p in &roms {
        let name = p.strip_prefix(Path::new(ROOT)).unwrap_or(p).display().to_string();
        compare_with_lockstep(&Cartridge::load(p).unwrap(), None, 90, &name);
    }
}

// ---------------------------------------------------------------------- TxSROM

/// [`cart`] as mapper 118 (TxSROM), with the same images.
fn txsrom_cart(prg: &[u8], flags6: u8) -> Cartridge {
    let mut img = image(prg, 0, flags6);
    (img[6], img[7]) = (img[6] & 0x0F | 0x60, img[7] & 0x0F | 0x70);
    Cartridge::from_bytes(&img).unwrap()
}

/// CIRAM page of each 1 KiB of $2000-$3FFF, as the PPU addresses them.
fn nametables(m: &Mapper) -> [u8; 8] {
    std::array::from_fn(|i| match m.nametable((0x2000 + 0x400 * i as u16) >> 10) {
        Nametable::Ciram(page) => page,
        Nametable::Board => panic!("nametable {i} on the board"),
    })
}

/// Write bank register `r` (with the bank select's other bits from `select`).
fn set_bank(nes: &mut Nes, select: u8, r: u8, value: u8) {
    write(nes, 0x8000, select | r);
    write(nes, 0x8001, value);
}

#[test]
fn txsrom_chr_banks_select_the_nametables() {
    // Vertical mirroring in the header, which the board ignores.
    let mut nes = Nes::new(&txsrom_cart(&idle_prg(), 0x01)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (118, "TxSROM"));
    // Power-on banks have bit 7 clear: everything shows CIRAM page 0.
    assert_eq!(nametables(&nes.bus.mapper), [0; 8]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenLow);
    // 2 KiB banks at $0000: R0 holds the page of $2000 and $2400, R1 that of $2800 and $2C00,
    // and R2-R5 those of $3000-$3FFF (PPU A12 high).
    set_bank(&mut nes, 0, 0, 0x81);
    assert_eq!(nametables(&nes.bus.mapper), [1, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::FourScreen, "no standard arrangement");
    set_bank(&mut nes, 0, 1, 0x80);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh);
    set_bank(&mut nes, 0, 0, 0x00);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    for (r, v) in [(2, 0x00), (3, 0x80), (4, 0x7F), (5, 0xFF)] {
        set_bank(&mut nes, 0, r, v);
    }
    assert_eq!(nametables(&nes.bus.mapper), [0, 0, 1, 1, 0, 1, 0, 1]);
    // Bit 7 is not a CHR bank bit.
    assert_eq!(chr_windows(&nes), [0, 1, 0, 1, 0, 0, 31, 31]);
    // Inverted, the 1 KiB banks R2-R5 map $0000-$0FFF and so select one nametable each.
    write(&mut nes, 0x8000, 0x80);
    assert_eq!(nametables(&nes.bus.mapper), [0, 1, 0, 1, 0, 0, 1, 1]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    // The mirroring register is not connected.
    for v in [0, 1] {
        assert!(!nes.bus.mapper.write_reaches_ppu(0xA000, v));
        write(&mut nes, 0xA000, v);
        assert_eq!(nametables(&nes.bus.mapper), [0, 1, 0, 1, 0, 0, 1, 1]);
    }

    // Neither is four-screen mirroring in the header; submappers mean nothing.
    let four = Mapper::new(&txsrom_cart(&idle_prg(), 0x08)).unwrap();
    assert_eq!(four.mirroring(), Mirroring::SingleScreenLow);
    let mut img = image(&idle_prg(), 1, 0);
    (img[6], img[7]) = (img[6] & 0x0F | 0x60, img[7] & 0x0F | 0x70);
    assert_eq!(Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap().name(), "TxSROM", "submapper 1");
}

#[test]
fn txsrom_ppudata_reaches_the_selected_page() {
    let mut nes = Nes::new(&txsrom_cart(&idle_prg(), 0)).unwrap();
    let poke = |nes: &mut Nes, addr: u16, value: u8| {
        write(nes, 0x2006, (addr >> 8) as u8);
        write(nes, 0x2006, addr as u8);
        write(nes, 0x2007, value);
    };
    // $2C10 through R1 (page 1), $2010 through R0 (page 0), $3010 through R2 (page 1).
    set_bank(&mut nes, 0, 1, 0x80);
    set_bank(&mut nes, 0, 2, 0x80);
    poke(&mut nes, 0x2C10, 0x11);
    poke(&mut nes, 0x2010, 0x22);
    poke(&mut nes, 0x3020, 0x33);
    let ppu = &nes.bus.ppu;
    let peek = |addr| ppu.peek_vram(&nes.bus.mapper, addr);
    assert_eq!((peek(0x2410), peek(0x2810), peek(0x2420), peek(0x2820)), (0x22, 0x11, 0x00, 0x33));
    assert_eq!(peek(0x3010), 0x11, "$3000 shows page 1 like $2800");

    // A palette read fills the buffer with the byte the board shows at $3Fxx itself: R5
    // selects page 0 for $3C00-$3FFF, where $2C00-$2FFF shows page 1 through R1.
    poke(&mut nes, 0x2F10, 0x44);
    poke(&mut nes, 0x2310, 0x55);
    set_bank(&mut nes, 0, 5, 0x00);
    write(&mut nes, 0x2006, 0x3F);
    write(&mut nes, 0x2006, 0x10);
    nes.bus.read_access(0x2007);
    // The next read below the palette returns the buffer.
    write(&mut nes, 0x2006, 0x20);
    write(&mut nes, 0x2006, 0x00);
    assert_eq!(nes.bus.read_access(0x2007), 0x55, "buffer from $3F10 (page 0), not $2F10 (page 1)");
}

#[test]
fn txsrom_save_state_restores_the_nametables() {
    let mut nes = Nes::new(&txsrom_cart(&idle_prg(), 0)).unwrap();
    for (r, v) in [(2, 0x80), (3, 0x01), (4, 0x82), (5, 0x83)] {
        set_bank(&mut nes, 0x80, r, v);
    }
    let state = nes.save_state();
    let pages = nametables(&nes.bus.mapper);
    assert_eq!(pages[..4], [1, 0, 1, 1]);
    assert!(matches!(nes.bus.mapper.snapshot(), MapperSnapshot::Mmc3 { .. }));
    write(&mut nes, 0x8000, 0x00);
    assert_ne!(nametables(&nes.bus.mapper), pages);
    nes.load_state(&state).unwrap();
    assert_eq!(nametables(&nes.bus.mapper), pages);
    nes.power_on();
    assert_eq!(nametables(&nes.bus.mapper), [0; 8]);
}

const RED: u8 = 0x16;
const GREEN: u8 = 0x2A;

/// A TxSROM program that fills CIRAM page 1 with tile $FF in palette 3 (green) through R0 and
/// page 0 with tile $00 in palette 0 (red), scrolls so that the screen shows a quarter of
/// each nametable, turns the background on (from the pattern table that `ctrl` selects), and
/// then in a loop of varying length writes the bank registers R0-R5 from a table, with and
/// without the CHR inversion and with bit 7 set or clear, and $A000, which must do nothing.
fn txsrom_render_program(ctrl: u8) -> Vec<u8> {
    let mut a = Asm::new(0xE000);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("pal").abs(0xBD, 0xFC00).abs(STA_ABS, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal");
    // R0 = $80: $2000 is page 1; then R0 = 0: page 0.
    for (r0, fill) in [(0x80u8, 0xFFu8), (0x00, 0x00)] {
        a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x8000).op(&[LDA_IMM, r0]).abs(STA_ABS, 0x8001);
        a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
        a.op(&[LDA_IMM, fill, 0xA2, 0x00, 0xA0, 0x04]); // LDX #0 LDY #4
        let label = if fill == 0 { "fill0" } else { "fill1" };
        a.label(label).abs(STA_ABS, 0x2007).op(&[0xE8]).branch(BNE, label).op(&[0x88]).branch(BNE, label);
    }
    a.op(&[LDA_IMM, 0x80]).abs(STA_ABS, 0x2005).op(&[LDA_IMM, 0x78]).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, ctrl]).abs(STA_ABS, 0x2000).op(&[LDA_IMM, 0x0A]).abs(STA_ABS, 0x2001);
    // INX TXA AND #$1F ASL TAY: the next pair of the table at $FD00 (select, bank).
    a.label("main").op(&[0xE8, 0x8A, AND_IMM, 0x1F, 0x0A, 0xA8]);
    a.abs(0xB9, 0xFD00).abs(STA_ABS, 0x8000).abs(0xB9, 0xFD01).abs(STA_ABS, 0x8001);
    a.op(&[0x8A]).abs(STA_ABS, 0xA000); // TXA STA $A000
    a.op(&[0x8A, AND_IMM, 0x1F, 0xA8, 0xC8]); // TXA AND #$1F TAY INY: wait 1-32 rounds
    a.label("delay").op(&[0x88]).branch(BNE, "delay");
    a.jump(JMP, "main");
    let (code, labels) = a.finish();

    let mut prg = idle_prg();
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    for p in 0..8 {
        let color = if p % 4 == 3 { GREEN } else { RED };
        prg[last + 0x1C00 + 4 * p..][..4].copy_from_slice(&[0x0F, color, color, color]);
    }
    for k in 0..32u8 {
        let select = (k % 6) | if k / 6 % 2 == 1 { 0x80 } else { 0 };
        let bank = k.wrapping_mul(0x5B) ^ k >> 2;
        prg[last + 0x1D00 + 2 * usize::from(k)..][..2].copy_from_slice(&[select, bank]);
    }
    for (i, v) in [labels["reset"]; 3].iter().enumerate() {
        prg[last + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    prg
}

#[test]
fn txsrom_mid_frame_switches_render_like_dot_by_dot() {
    for ctrl in [0x00, 0x10] {
        let what = format!("TxSROM, $2000 = {ctrl:#04x}");
        let cart = txsrom_cart(&txsrom_render_program(ctrl), 0);
        let mut fast = Nes::new(&cart).unwrap();
        let mut dots = Nes::new(&cart).unwrap();
        dots.bus.ppu.fast_path = false;
        // Caught up at every dot: a write that switches the nametables without catching the
        // PPU up first would show here.
        let mut lockstep = Nes::new(&cart).unwrap();
        lockstep.bus.set_ppu_lockstep(true);
        for frame in 0..8 {
            fast.run_frame();
            dots.run_frame();
            lockstep.run_frame();
            fast.bus.sync_ppu();
            dots.bus.sync_ppu();
            assert!(fast.frame_buffer() == dots.frame_buffer(), "{what}: frame {frame}: pixels differ (dots)");
            assert!(fast.frame_buffer() == lockstep.frame_buffer(), "{what}: frame {frame}: pixels differ (lockstep)");
            assert!(fast.save_state() == dots.save_state(), "{what}: frame {frame}: state differs");
        }
        let colors = |c: u8| fast.frame_buffer().iter().filter(|&&p| p as u8 & 0x3F == c).count();
        assert!(colors(RED) > 1000 && colors(GREEN) > 1000, "{what}: both pages show");
    }
}

// ---------------------------------------------------------------------- TQROM

/// [`image`] as mapper 119 (TQROM): its 32 KiB of CHR-ROM, and the CHR-RAM that byte 11 of
/// the NES 2.0 header gives as `chr_ram`, or an iNES 1.0 header for `None`.
fn tqrom_image(prg: &[u8], chr_ram: Option<u8>) -> Vec<u8> {
    let mut img = image(prg, 0, 0);
    (img[6], img[7]) = (img[6] & 0x0F | 0x70, img[7] & 0x0F | 0x70);
    match chr_ram {
        Some(size) => img[11] = size,
        None => {
            img[7] &= 0xF0;
            img[8..16].fill(0);
        }
    }
    img
}

/// [`tqrom_image`] with the board's 8 KiB of CHR-RAM.
fn tqrom_cart(prg: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&tqrom_image(prg, Some(0x07))).unwrap()
}

/// Write `value` to PPU `addr` through $2006/$2007.
fn ppu_poke(nes: &mut Nes, addr: u16, value: u8) {
    write(nes, 0x2006, (addr >> 8) as u8);
    write(nes, 0x2006, addr as u8);
    write(nes, 0x2007, value);
}

#[test]
fn tqrom_bank_bit_6_selects_chr_ram() {
    let mut nes = Nes::new(&tqrom_cart(&idle_prg())).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (119, "TQROM"));
    // The pattern memory is the 32 KiB of CHR-ROM, then the 8 KiB of CHR-RAM.
    assert_eq!(nes.bus.mapper.chr_len(), 0xA000);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
    // Mark each 1 KiB bank of the RAM, which banks $40-$47 select, through R2 ($1000).
    let ram = |bank: u8| 0xA0 | bank;
    for bank in 0..8 {
        set_bank(&mut nes, 0, 2, 0x40 | bank);
        ppu_poke(&mut nes, 0x1000, ram(bank));
    }
    // Bits 3-5 do not address the RAM, and bit 7 addresses neither memory.
    for (r, v) in [(2, 0x43), (3, 0x7D), (4, 0xC6), (5, 0x81)] {
        set_bank(&mut nes, 0, r, v);
    }
    assert_eq!(chr_windows(&nes)[4..], [ram(3), ram(5), ram(6), 1]);
    // The 2 KiB banks too, with the low bit ignored.
    set_bank(&mut nes, 0, 0, 0x45);
    set_bank(&mut nes, 0, 1, 0x1F);
    assert_eq!(chr_windows(&nes)[..4], [ram(4), ram(5), 30, 31]);
    write(&mut nes, 0x8000, 0x80);
    assert_eq!(chr_windows(&nes), [ram(3), ram(5), ram(6), 1, ram(4), ram(5), 30, 31]);
    let Mapper::Mmc3(board) = &nes.bus.mapper else { panic!() };
    assert_eq!((board.chr_window(0), board.chr_window(3)), ((true, 3), (false, 1)));
    // Writes reach the RAM; the ROM ignores them.
    let rom = nes.bus.mapper.chr_peek(0x410);
    ppu_poke(&mut nes, 0x0010, 0x66);
    ppu_poke(&mut nes, 0x0C10, !rom);
    let chr = |offset| nes.bus.mapper.chr_peek(offset);
    assert_eq!((chr(0x8000 + 0xC10), chr(0x410)), (0x66, rom));
    assert_eq!(nes.bus.mapper.ppu_peek(0x0010), 0x66);
    // The view of the batched renderer follows.
    let view = nes.bus.mapper.chr_view();
    for addr in 0..0x2000u16 {
        assert_eq!(view.read(addr), nes.bus.mapper.ppu_peek(addr), "${addr:04X}");
    }
}

#[test]
fn tqrom_chr_ram_size() {
    let chr_len = |img: Vec<u8>| Mapper::new(&Cartridge::from_bytes(&img).unwrap()).map(|m| m.chr_len());
    // iNES 1.0 gives no size: the board's 8 KiB.
    assert_eq!(chr_len(tqrom_image(&idle_prg(), None)).unwrap(), 0xA000);
    assert_eq!(chr_len(tqrom_image(&idle_prg(), Some(0x00))).unwrap(), 0xA000);
    assert_eq!(chr_len(tqrom_image(&idle_prg(), Some(0x08))).unwrap(), 0xC000, "16 KiB");
    // Without CHR-ROM the board makes no sense.
    let mut img = tqrom_image(&idle_prg(), Some(0x07));
    img[5] = 0;
    img.truncate(16 + PRG_BANKS * 0x2000);
    assert!(chr_len(img).is_err());
}

#[test]
fn tqrom_save_state_keeps_the_chr_ram() {
    let mut nes = Nes::new(&tqrom_cart(&idle_prg())).unwrap();
    set_bank(&mut nes, 0, 0, 0x42);
    ppu_poke(&mut nes, 0x0123, 0x5A);
    // Only the RAM is saved.
    match nes.bus.mapper.snapshot() {
        MapperSnapshot::Mmc3 { chr_ram: Some(ram), .. } => assert_eq!((ram.len(), ram[0x923]), (0x2000, 0x5A)),
        snap => panic!("{snap:?}"),
    }
    let state = nes.save_state();
    ppu_poke(&mut nes, 0x0123, 0x00);
    set_bank(&mut nes, 0, 0, 0x02);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.ppu_peek(0x0123), 0x5A);
    // States of an MMC3 board, without CHR-RAM, do not fit.
    let mmc3 = Mapper::new(&cart(&idle_prg(), 0, 0)).unwrap().snapshot();
    assert!(nes.bus.mapper.restore(&mmc3).is_err());
}

const BLUE: u8 = 0x12;

/// A TQROM program that fills the CHR-RAM with tiles of color 2 (green) through R0-R5, the
/// nametable at $2000 with tiles $00-$FF, turns the background on (from the pattern table
/// that `ctrl` selects), and then in a loop of varying length writes the bank registers R0-R5
/// from a table, with and without the CHR inversion, selecting the RAM or the ROM (whose
/// tiles mix red, green and blue).
fn tqrom_render_program(ctrl: u8) -> Vec<u8> {
    let mut a = Asm::new(0xE000);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("pal").abs(0xBD, 0xFC00).abs(STA_ABS, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal");
    // R0-R5 = $40, $42, $44-$47: the 8 KiB of RAM at $0000-$1FFF.
    for (r, bank) in [0x40u8, 0x42, 0x44, 0x45, 0x46, 0x47].into_iter().enumerate() {
        a.op(&[LDA_IMM, r as u8]).abs(STA_ABS, 0x8000).op(&[LDA_IMM, bank]).abs(STA_ABS, 0x8001);
    }
    // Tiles of plane 0 clear and plane 1 set: TXA AND #8 BEQ +2 LDA #$FF STA $2007.
    a.op(&[LDA_IMM, 0x00]).abs(STA_ABS, 0x2006).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00, 0xA0, 0x20]); // LDX #0 LDY #32
    a.label("chr").op(&[0x8A, AND_IMM, 0x08]).branch(BEQ, "plane0").op(&[LDA_IMM, 0xFF]);
    a.label("plane0").abs(STA_ABS, 0x2007).op(&[0xE8]).branch(BNE, "chr").op(&[0x88]).branch(BNE, "chr");
    // Tile numbers $00-$FF, four times, in the nametable at $2000 and its attributes.
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x04]); // LDY #4
    a.label("nt").op(&[0x8A]).abs(STA_ABS, 0x2007).op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt");
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, ctrl]).abs(STA_ABS, 0x2000).op(&[LDA_IMM, 0x0A]).abs(STA_ABS, 0x2001);
    // INX TXA AND #$1F ASL TAY: the next pair of the table at $FD00 (select, bank).
    a.label("main").op(&[0xE8, 0x8A, AND_IMM, 0x1F, 0x0A, 0xA8]);
    a.abs(0xB9, 0xFD00).abs(STA_ABS, 0x8000).abs(0xB9, 0xFD01).abs(STA_ABS, 0x8001);
    a.op(&[0x8A, AND_IMM, 0x1F, 0xA8, 0xC8]); // TXA AND #$1F TAY INY: wait 1-32 rounds
    a.label("delay").op(&[0x88]).branch(BNE, "delay");
    a.jump(JMP, "main");
    let (code, labels) = a.finish();

    let mut prg = idle_prg();
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    for p in 0..8 {
        prg[last + 0x1C00 + 4 * p..][..4].copy_from_slice(&[0x0F, RED, GREEN, BLUE]);
    }
    for k in 0..32u8 {
        let select = (k % 6) | if k / 6 % 2 == 1 { 0x80 } else { 0 };
        // Two banks of three from the RAM; bit 7 varies, which selects nothing.
        let ram = if k % 3 == 2 { 0 } else { 0x40 };
        let bank = (k.wrapping_mul(0x5B) ^ k >> 2) & 0xBF | ram;
        prg[last + 0x1D00 + 2 * usize::from(k)..][..2].copy_from_slice(&[select, bank]);
    }
    for (i, v) in [labels["reset"]; 3].iter().enumerate() {
        prg[last + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    prg
}

#[test]
fn tqrom_mid_frame_switches_render_like_dot_by_dot() {
    for ctrl in [0x00, 0x10] {
        let what = format!("TQROM, $2000 = {ctrl:#04x}");
        let cart = tqrom_cart(&tqrom_render_program(ctrl));
        let mut fast = Nes::new(&cart).unwrap();
        let mut dots = Nes::new(&cart).unwrap();
        dots.bus.ppu.fast_path = false;
        // Caught up at every dot: a write that switches the banks without catching the PPU up
        // first would show here.
        let mut lockstep = Nes::new(&cart).unwrap();
        lockstep.bus.set_ppu_lockstep(true);
        let mut runs = 0;
        for frame in 0..8 {
            fast.run_frame();
            dots.run_frame();
            lockstep.run_frame();
            fast.bus.sync_ppu();
            dots.bus.sync_ppu();
            assert!(fast.frame_buffer() == dots.frame_buffer(), "{what}: frame {frame}: pixels differ (dots)");
            assert!(fast.frame_buffer() == lockstep.frame_buffer(), "{what}: frame {frame}: pixels differ (lockstep)");
            assert!(fast.save_state() == dots.save_state(), "{what}: frame {frame}: state differs");
            // Tiles of the RAM: 64 green pixels in a row, which the ROM's tiles do not give.
            runs += fast.frame_buffer().chunks(64).filter(|run| run.iter().all(|&p| p as u8 & 0x3F == GREEN)).count();
        }
        let colors = |c: u8| fast.frame_buffer().iter().filter(|&&p| p as u8 & 0x3F == c).count();
        assert!(colors(RED) > 1000 && colors(BLUE) > 1000, "{what}: the ROM shows");
        assert!(runs > 100, "{what}: the RAM shows ({runs} runs)");
    }
}

// ---------------------------------------------------------------------- MMC6

/// [`cart`] as an MMC6 (submapper 1) whose header gives 1 KiB of PRG-NVRAM with the battery,
/// or of PRG-RAM without it.
fn mmc6_cart(battery: bool) -> Cartridge {
    let mut img = image(&idle_prg(), 1, u8::from(battery) << 1);
    img[10] = if battery { 0x40 } else { 0x04 };
    Cartridge::from_bytes(&img).unwrap()
}

/// Read `addr` with `open_bus` left on the data bus.
fn read_with_bus(nes: &mut Nes, addr: u16, open_bus: u8) -> u8 {
    nes.bus.open_bus = open_bus;
    nes.bus.read_access(addr)
}

#[test]
fn mmc6_ram_halves_and_enables() {
    let mut nes = Nes::new(&mmc6_cart(false)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (4, "MMC6"));
    // The RAM is in the chip: no PRG-RAM in the arena. Until the CPU can read a half of it,
    // $7000-$7FFF take the slow path.
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
    assert_eq!([0x6000, 0x7000, 0x7800].map(|a| nes.bus.arena.access(a)), [Access::None; 3]);
    // Power-on: $8000 bit 5 is clear, which holds $A001 at 0 and ignores writes to it.
    write(&mut nes, 0xA001, 0xF0);
    assert_eq!(read_with_bus(&mut nes, 0x7000, 0x5A), 0x5A, "open bus");
    // Bit 5 set: both halves read and written.
    write(&mut nes, 0x8000, 0x20);
    write(&mut nes, 0xA001, 0xF0);
    write(&mut nes, 0x7000, 0x11);
    write(&mut nes, 0x73FF, 0x22);
    // 1 KiB at $7000-$73FF, repeated through $7FFF; $6000-$6FFF is open bus. Reads take the
    // fast path, writes the slow one.
    assert_eq!([0x6000, 0x7000, 0x7800].map(|a| nes.bus.arena.access(a)), [Access::None, Access::Read, Access::Read]);
    assert_eq!([0x7400, 0x7C00, 0x77FF, 0x7FFF].map(|a| nes.bus.read_access(a)), [0x11, 0x11, 0x22, 0x22]);
    write(&mut nes, 0x7A00, 0x33); // $7200
    assert_eq!(nes.bus.read_access(0x7200), 0x33);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x5A), 0x5A);
    write(&mut nes, 0x6000, 0x44);
    assert!([0x7000, 0x7200, 0x73FF].iter().all(|&a| nes.bus.peek(a) != 0x44), "a $6000 write reached the RAM");

    // $30 (the games' usual value): the first half read and written, the second reads 0 and
    // takes no writes.
    write(&mut nes, 0xA001, 0x30);
    assert_eq!([0x7000, 0x7200, 0x73FF].map(|a| read_with_bus(&mut nes, a, 0x5A)), [0x11, 0, 0]);
    write(&mut nes, 0x7200, 0x55);
    write(&mut nes, 0x7001, 0x66);
    // $B0: the second half read too, but not written.
    write(&mut nes, 0xA001, 0xB0);
    assert_eq!([0x7001, 0x7200].map(|a| nes.bus.read_access(a)), [0x66, 0x33]);
    write(&mut nes, 0x7200, 0x77);
    assert_eq!(nes.bus.read_access(0x7200), 0x33);
    // $80: only the second half read; the first reads 0.
    write(&mut nes, 0xA001, 0x80);
    assert_eq!([0x7000, 0x7200].map(|a| read_with_bus(&mut nes, a, 0x5A)), [0, 0x33]);
    // $50: write enables without read enables write nothing, and neither half answers.
    write(&mut nes, 0xA001, 0x50);
    write(&mut nes, 0x7000, 0x88);
    write(&mut nes, 0x7200, 0x88);
    assert_eq!([0x7000, 0x7200].map(|a| read_with_bus(&mut nes, a, 0x5A)), [0x5A, 0x5A]);
    assert_eq!(nes.bus.peek(0x7000), nes.bus.open_bus, "the debugger reads what the CPU does");
    write(&mut nes, 0xA001, 0xF0);
    assert_eq!([0x7000, 0x7200].map(|a| nes.bus.read_access(a)), [0x11, 0x33]);
    assert_eq!(nes.bus.peek(0x7200), 0x33);

    // Clearing $8000 bit 5 sets $A001 to 0, which setting it again leaves.
    write(&mut nes, 0x8000, 0x06);
    assert_eq!(read_with_bus(&mut nes, 0x7000, 0x5A), 0x5A);
    write(&mut nes, 0x8000, 0x26);
    assert_eq!(read_with_bus(&mut nes, 0x7000, 0x5A), 0x5A);
    let Mapper::Mmc3(board) = &nes.bus.mapper else { panic!() };
    assert_eq!(board.mmc6_ram_access(), Some([Access::None; 2]));
    write(&mut nes, 0xA001, 0xB0);
    let Mapper::Mmc3(board) = &nes.bus.mapper else { panic!() };
    assert_eq!(board.mmc6_ram_access(), Some([Access::ReadWrite, Access::Read]));
    assert_eq!(nes.bus.read_access(0x7000), 0x11);
    // Bit 5 of $8000 leaves the banks alone: R6 (0) at $8000 in PRG mode 0.
    assert_eq!(prg_windows(&nes), [0, 1, 6, 7]);
}

/// Every read of $6000-$7FFF, with $5A left on the data bus: through the fast path where the
/// arena maps the address, through the slow path, and by the debugger.
fn mmc6_reads(nes: &mut Nes) -> [Vec<u8>; 3] {
    let mut path = |slow| {
        nes.bus.arena.set_force_slow(slow);
        (0x6000..0x8000).map(|a| read_with_bus(nes, a, 0x5A)).collect()
    };
    let (fast, slow) = (path(false), path(true));
    nes.bus.arena.set_force_slow(false);
    nes.bus.open_bus = 0x5A;
    [fast, slow, (0x6000..0x8000).map(|a| nes.bus.peek(a)).collect()]
}

#[test]
fn mmc6_fast_path_reads_what_the_board_holds() {
    let mut nes = Nes::new(&mmc6_cart(true)).unwrap();
    let check = |nes: &mut Nes, what: &str| {
        let [fast, slow, peek] = mmc6_reads(nes);
        assert!(fast == slow && peek == slow, "{what}: the fast path, the slow path and peek differ");
    };
    write(&mut nes, 0x8000, 0x20);
    write(&mut nes, 0xA001, 0xF0);
    for i in 0..0x400 {
        write(&mut nes, 0x7000 + i, (i * 7) as u8 | 1);
    }
    for ctl in [0xF0, 0x30, 0xB0, 0x80, 0x20, 0xA0, 0x50, 0x00, 0xC0, 0x70, 0xF0] {
        write(&mut nes, 0xA001, ctl);
        // A write to each half, through a mirror.
        write(&mut nes, 0x7523, ctl ^ 0xFF);
        write(&mut nes, 0x7F45, ctl ^ 0xFF);
        check(&mut nes, &format!("$A001 = ${ctl:02X}"));
    }
    assert_eq!(nes.bus.read_access(0x7123), 0x0F);

    // The RAM changed by other means than the CPU while a half can be read: battery data, a
    // state, the power button.
    write(&mut nes, 0xA001, 0xB0);
    let state = nes.save_state();
    nes.load_battery_ram(&[0xEE; 0x400]);
    check(&mut nes, "battery data loaded");
    assert_eq!(nes.bus.read_access(0x7E00), 0xEE);
    nes.load_state(&state).unwrap();
    check(&mut nes, "state loaded");
    assert_eq!(nes.bus.read_access(0x7123), 0x0F);
    let mut plain = Nes::new(&mmc6_cart(false)).unwrap();
    write(&mut plain, 0x8000, 0x20);
    write(&mut plain, 0xA001, 0xF0);
    write(&mut plain, 0x7000, 0x12);
    plain.power_on();
    write(&mut plain, 0x8000, 0x20);
    write(&mut plain, 0xA001, 0xF0);
    check(&mut plain, "power-on");
    assert_eq!(plain.bus.read_access(0x7000), 0);
    // A debugger poke would not reach the board's RAM through the arena, so it writes nothing.
    assert!(!nes.bus.arena.poke(0x7123, 0x99));
    check(&mut nes, "poke");
    assert_eq!(nes.bus.read_access(0x7123), 0x0F);
}

#[test]
fn mmc6_battery_keeps_the_ram() {
    let mut nes = Nes::new(&mmc6_cart(true)).unwrap();
    write(&mut nes, 0x8000, 0x20);
    write(&mut nes, 0xA001, 0xF0);
    write(&mut nes, 0x7000, 0x55);
    write(&mut nes, 0x73FF, 0xAA);
    let saved = nes.battery_ram();
    assert_eq!(saved.len(), 0x400);
    assert_eq!((saved[0], saved[0x3FF]), (0x55, 0xAA));
    // The power button keeps it, and disables it.
    nes.power_on();
    assert_eq!(read_with_bus(&mut nes, 0x7000, 0x01), 0x01);
    write(&mut nes, 0x8000, 0x20);
    write(&mut nes, 0xA001, 0x30);
    assert_eq!(nes.bus.read_access(0x7000), 0x55);
    // A save file restores it.
    let mut fresh = Nes::new(&mmc6_cart(true)).unwrap();
    let mut data = saved.clone();
    data[1] = 0x42;
    fresh.load_battery_ram(&data);
    write(&mut fresh, 0x8000, 0x20);
    write(&mut fresh, 0xA001, 0xF0);
    assert_eq!([0x7000, 0x7001, 0x73FF].map(|a| fresh.bus.read_access(a)), [0x55, 0x42, 0xAA]);

    // Without the battery, there is nothing to save, and the power button clears the RAM.
    let mut nes = Nes::new(&mmc6_cart(false)).unwrap();
    write(&mut nes, 0x8000, 0x20);
    write(&mut nes, 0xA001, 0x30);
    write(&mut nes, 0x7010, 0x5A);
    assert!(nes.battery_ram().is_empty());
    nes.power_on();
    write(&mut nes, 0x8000, 0x20);
    write(&mut nes, 0xA001, 0x30);
    assert_eq!(nes.bus.read_access(0x7010), 0);
}

#[test]
fn mmc6_save_state_restores_the_ram_and_enables() {
    let mut nes = Nes::new(&mmc6_cart(true)).unwrap();
    for (addr, v) in [(0x8000, 0x67), (0x8001, 3), (0xA001, 0xF0), (0x7000, 0x12), (0x7200, 0x34), (0xA001, 0x30)] {
        write(&mut nes, addr, v);
    }
    let state = nes.save_state();
    let snap = nes.bus.mapper.snapshot();
    assert!(matches!(&snap, MapperSnapshot::Mmc6 { ram, .. } if ram[0] == 0x12 && ram[0x200] == 0x34), "{snap:?}");
    for (addr, v) in [(0xA001, 0xF0), (0x7000, 0x56), (0x7200, 0x78), (0x8000, 0x07)] {
        write(&mut nes, addr, v);
    }
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.snapshot(), snap);
    assert_eq!([0x7000, 0x7200].map(|a| nes.bus.read_access(a)), [0x12, 0]);
    write(&mut nes, 0xA001, 0xB0);
    assert_eq!(nes.bus.read_access(0x7200), 0x34);
    // The MMC3 and the MMC6 do not take each other's states.
    let mut mmc3 = Mapper::new(&cart(&idle_prg(), 0, 0)).unwrap();
    let mut mmc6 = Mapper::new(&mmc6_cart(false)).unwrap();
    let (mmc3_snap, mmc6_snap) = (mmc3.snapshot(), mmc6.snapshot());
    assert!(mmc3.restore(&mmc6_snap).is_err() && mmc6.restore(&mmc3_snap).is_err());
}

// ---------------------------------------------------------------------- NES-QJ

/// 8 KiB PRG-ROM banks and 1 KiB CHR-ROM banks of a NES-QJ image: two blocks of 128 KiB of
/// each.
const QJ_PRG_BANKS: usize = 32;
const QJ_CHR_BANKS: usize = 256;

/// NES-QJ (mapper 47) image of `prg` (256 KiB) and 256 KiB of CHR-ROM whose 1 KiB banks start
/// with their bank number, as [`image`] makes them: NES 2.0 without PRG-RAM, or iNES 1.0,
/// which implies 8 KiB.
fn qj_image(prg: &[u8], nes20: bool) -> Vec<u8> {
    multicart_image(47, prg, nes20)
}

/// [`qj_image`] for `mapper`.
fn multicart_image(mapper: u8, prg: &[u8], nes20: bool) -> Vec<u8> {
    let mut img = vec![b'N', b'E', b'S', 0x1A, 16, 32, mapper << 4, mapper & 0xF0 | if nes20 { 0x08 } else { 0 }];
    img.resize(16, 0);
    img.extend_from_slice(prg);
    for bank in 0..QJ_CHR_BANKS {
        img.push(bank as u8);
        img.extend((1..0x400u32).map(|i| (i.wrapping_mul(37) ^ (i >> 3) ^ (bank as u32 * 11)) as u8));
    }
    img
}

fn qj_cart(prg: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&qj_image(prg, true)).unwrap()
}

/// PRG-ROM offset of the last 8 KiB bank of `block`, which $E000 shows.
fn qj_last_bank(block: usize) -> usize {
    (block * QJ_PRG_BANKS / 2 + QJ_PRG_BANKS / 2 - 1) * 0x2000
}

/// [`idle_prg`] for NES-QJ: bank markers, and in the last bank of each block the endless loop
/// at $E001 and the vectors.
fn qj_idle_prg() -> Vec<u8> {
    multicart_idle_prg(&[qj_last_bank(0), qj_last_bank(1)])
}

/// [`qj_idle_prg`] with the loop and the vectors at the PRG-ROM offsets `last` of the last banks
/// of the blocks.
fn multicart_idle_prg(last: &[usize]) -> Vec<u8> {
    let mut prg = vec![0xEA; QJ_PRG_BANKS * 0x2000];
    for b in 0..QJ_PRG_BANKS {
        prg[b * 0x2000] = b as u8;
    }
    for &last in last {
        prg[last + 1..last + 4].copy_from_slice(&[0x4C, 0x01, 0xE0]); // $E001: JMP $E001
        prg[last + 0x1FFA..last + 0x2000].copy_from_slice(&[0x01, 0xE0, 0x01, 0xE0, 0x01, 0xE0]);
    }
    prg
}

#[test]
fn qj_block_register_selects_half_of_each_rom() {
    let mut nes = Nes::new(&qj_cart(&qj_idle_prg())).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (47, "NES-QJ"));
    // Power-on: block 0, whose last two banks are fixed.
    assert_eq!(prg_windows(&nes), [0, 1, 14, 15]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
    // The MMC3 addresses 128 KiB of each ROM: bank numbers wrap within the block.
    set_bank(&mut nes, 0, 6, 0x13);
    set_bank(&mut nes, 0, 2, 0xC9);
    assert_eq!(prg_windows(&nes), [3, 1, 14, 15]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 0x49, 5, 6, 7]);
    // $A001 = $80 at power-on lets writes through, at any address of $6000-$7FFF; only bit 0
    // counts.
    write(&mut nes, 0x7FFF, 0xFF);
    assert_eq!(prg_windows(&nes), [19, 17, 30, 31]);
    assert_eq!(chr_windows(&nes), [128, 129, 130, 131, 0xC9, 133, 134, 135]);
    assert_eq!(nes.bus.read_access(0xE000), 31, "fastmem view follows the switch");
    let view = nes.bus.mapper.chr_view();
    for addr in 0..0x2000u16 {
        assert_eq!(view.read(addr), nes.bus.mapper.ppu_peek(addr), "${addr:04X}");
    }
    // Writes reach the register only while $A001 enables the PRG-RAM and leaves it writable.
    for ctl in [0x00, 0x40, 0xC0, 0x3F] {
        write(&mut nes, 0xA001, ctl);
        write(&mut nes, 0x6000, 0);
        assert_eq!(prg_windows(&nes)[3], 31, "$A001 = {ctl:#04x}");
    }
    write(&mut nes, 0xA001, 0xBF);
    write(&mut nes, 0x6A5A, 0xFE);
    assert_eq!(prg_windows(&nes), [3, 1, 14, 15]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 0x49, 5, 6, 7]);
    let Mapper::Mmc3(board) = &nes.bus.mapper else { panic!() };
    assert_eq!(board.block(), Some(0));
}

#[test]
fn qj_has_no_prg_ram() {
    for nes20 in [true, false] {
        let cart = Cartridge::from_bytes(&qj_image(&qj_idle_prg(), nes20)).unwrap();
        assert_eq!(cart.header.total_prg_ram(), if nes20 { 0 } else { 0x2000 }, "NES 2.0: {nes20}");
        let mut nes = Nes::new(&cart).unwrap();
        // Whatever the header says: the register takes the writes, and cannot be read.
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
        assert_eq!([0x6000, 0x7FFF].map(|a| nes.bus.arena.access(a)), [Access::None; 2]);
        write(&mut nes, 0x6000, 1);
        assert_eq!(prg_windows(&nes)[3], 31, "NES 2.0: {nes20}");
        assert_eq!([0x6000, 0x7FFF].map(|a| read_with_bus(&mut nes, a, 0x5C)), [0x5C; 2], "open bus");
        assert!(nes.battery_ram().is_empty());
    }
}

#[test]
fn qj_blocks_wrap_around_a_smaller_prg_rom() {
    // 192 KiB of PRG-ROM (CHR sizes are powers of two): block 1 runs past its end, and its
    // banks there wrap around to the start, as the MMC3's own bank numbers wrap around a
    // smaller ROM.
    let mut img = qj_image(&qj_idle_prg(), true);
    img[4] = 12;
    img.drain(16 + 0x30000..16 + QJ_PRG_BANKS * 0x2000);
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    assert_eq!(prg_windows(&nes), [0, 1, 14, 15]);
    write(&mut nes, 0x6000, 1);
    assert_eq!(prg_windows(&nes), [16, 17, 6, 7]);
    assert_eq!(chr_windows(&nes), [128, 129, 130, 131, 132, 133, 134, 135]);
    assert_eq!(nes.bus.read_access(0xE000), 7, "fastmem view follows the switch");
}

#[test]
fn qj_power_and_reset_clear_the_block() {
    let mut nes = Nes::new(&qj_cart(&qj_idle_prg())).unwrap();
    // PRG mode 1, R6 = 5, CHR inversion; block 1.
    set_bank(&mut nes, 0xC0, 6, 5);
    write(&mut nes, 0x6000, 1);
    assert_eq!(prg_windows(&nes), [30, 17, 21, 31]);
    assert_eq!(chr_windows(&nes), [132, 133, 134, 135, 128, 129, 130, 131]);
    // The reset button clears the block register; the MMC3 keeps its registers.
    nes.reset();
    assert_eq!(prg_windows(&nes), [14, 1, 5, 15]);
    assert_eq!(chr_windows(&nes), [4, 5, 6, 7, 0, 1, 2, 3]);
    write(&mut nes, 0x6000, 1);
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 1, 14, 15]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn qj_save_state_keeps_the_block() {
    let mut nes = Nes::new(&qj_cart(&qj_idle_prg())).unwrap();
    set_bank(&mut nes, 0, 7, 9);
    write(&mut nes, 0x6000, 1);
    let state = nes.save_state();
    let snap = nes.bus.mapper.snapshot();
    assert!(matches!(snap, MapperSnapshot::Qj { block: 1, .. }), "{snap:?}");
    let (prg, chr) = (prg_windows(&nes), chr_windows(&nes));
    write(&mut nes, 0x6000, 0);
    assert_ne!(prg_windows(&nes), prg);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.snapshot(), snap);
    assert_eq!((prg_windows(&nes), chr_windows(&nes)), (prg, chr));
    assert_eq!(nes.bus.read_access(0xA000), 25, "fastmem view rebuilt");
    // The MMC3 and NES-QJ do not take each other's states.
    let mut mmc3 = Mapper::new(&cart(&idle_prg(), 0, 0)).unwrap();
    let mut qj = Mapper::new(&qj_cart(&qj_idle_prg())).unwrap();
    let (mmc3_snap, qj_snap) = (mmc3.snapshot(), qj.snapshot());
    assert!(mmc3.restore(&qj_snap).is_err() && qj.restore(&mmc3_snap).is_err());
}

/// A NES-QJ program, in the last bank of both blocks, that sets the palette, fills the
/// nametable at $2000 with tiles $00-$FF, turns the background on (from the pattern table that
/// `ctrl` selects), and then in a loop of varying length, from about one line to 40, writes
/// $A001 and the block register from the 32 pairs of `writes`.
fn qj_render_program(ctrl: u8, writes: &[(u8, u8)]) -> Vec<u8> {
    multicart_render_program(&[qj_last_bank(0), qj_last_bank(1)], ctrl, writes)
}

/// [`qj_render_program`] in the last banks of the blocks at the PRG-ROM offsets `last`.
fn multicart_render_program(last: &[usize], ctrl: u8, writes: &[(u8, u8)]) -> Vec<u8> {
    let mut a = Asm::new(0xE000);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("pal").abs(0xBD, 0xFC00).abs(STA_ABS, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal");
    // Tile numbers $00-$FF, four times, in the nametable at $2000 and its attributes.
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00, 0xA0, 0x04]); // LDX #0 LDY #4
    a.label("nt").op(&[0x8A]).abs(STA_ABS, 0x2007).op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt");
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, ctrl]).abs(STA_ABS, 0x2000).op(&[LDA_IMM, 0x0A]).abs(STA_ABS, 0x2001);
    // INX TXA AND #$1F ASL TAY: the next pair of the table at $FD00 ($A001, block).
    a.label("main").op(&[0xE8, 0x8A, AND_IMM, 0x1F, 0x0A, 0xA8]);
    a.abs(0xB9, 0xFD00).abs(STA_ABS, 0xA001).abs(0xB9, 0xFD01).abs(STA_ABS, 0x6000);
    // TXA AND #$1F TAY INY: wait 1-32 rounds of about 1.3 lines (LDA #20, SEC SBC #1 BNE).
    a.op(&[0x8A, AND_IMM, 0x1F, 0xA8, 0xC8]);
    a.label("delay").op(&[LDA_IMM, 20]);
    a.label("inner").op(&[0x38, 0xE9, 0x01]).branch(BNE, "inner").op(&[0x88]).branch(BNE, "delay");
    a.jump(JMP, "main");
    let (code, labels) = a.finish();

    let mut prg = multicart_idle_prg(last);
    for &last in last {
        prg[last..last + code.len()].copy_from_slice(&code);
        for p in 0..8 {
            prg[last + 0x1C00 + 4 * p..][..4].copy_from_slice(&[0x0F, RED, GREEN, BLUE]);
        }
        for (k, &(ctl, value)) in writes.iter().enumerate() {
            prg[last + 0x1D00 + 2 * k..][..2].copy_from_slice(&[ctl, value]);
        }
        for (i, v) in [labels["reset"]; 3].iter().enumerate() {
            prg[last + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
        }
    }
    prg
}

#[test]
fn qj_mid_frame_block_switches_render_like_dot_by_dot() {
    // Writes that reach the register and writes that $A001 keeps from it; bits 1-7 vary.
    let writes: Vec<(u8, u8)> = (0..32u8)
        .map(|k| ([0x80, 0x80, 0xC0, 0x00, 0x80, 0x40, 0x80, 0xBF][usize::from(k % 8)], k.wrapping_mul(0x5B) ^ k >> 1))
        .collect();
    let cart = |ctrl, writes: &[(u8, u8)]| qj_cart(&qj_render_program(ctrl, writes));
    mid_frame_block_switches("NES-QJ", cart, [0, 1], &writes);
}

/// Block switches while the PPU renders, on the cartridge that `cart` makes of
/// [`multicart_render_program`] for a value of $2000 and the 32 pairs of writes: `writes`
/// render alike with the batched PPU, one stepped dot by dot and one caught up at every dot,
/// and show lines of both CHR blocks, which the block register values `chr_blocks` select.
fn mid_frame_block_switches(
    board: &str,
    cart: impl Fn(u8, &[(u8, u8)]) -> Cartridge,
    chr_blocks: [u8; 2],
    writes: &[(u8, u8)],
) {
    for ctrl in [0x00, 0x10] {
        let what = format!("{board}, $2000 = {ctrl:#04x}");
        // The pictures of either CHR block alone.
        let only = |block: u8| {
            let mut nes = Nes::new(&cart(ctrl, &[(0x80, block); 32])).unwrap();
            for _ in 0..3 {
                nes.run_frame();
            }
            nes.frame_buffer().to_vec()
        };
        let (block0, block1) = (only(chr_blocks[0]), only(chr_blocks[1]));
        let cart = cart(ctrl, writes);
        let mut fast = Nes::new(&cart).unwrap();
        let mut dots = Nes::new(&cart).unwrap();
        dots.bus.ppu.fast_path = false;
        // Caught up at every dot: a write that switches the block without catching the PPU up
        // first would show here.
        let mut lockstep = Nes::new(&cart).unwrap();
        lockstep.bus.set_ppu_lockstep(true);
        let mut lines = [0; 2];
        for frame in 0..8 {
            fast.run_frame();
            dots.run_frame();
            lockstep.run_frame();
            fast.bus.sync_ppu();
            dots.bus.sync_ppu();
            assert!(fast.frame_buffer() == dots.frame_buffer(), "{what}: frame {frame}: pixels differ (dots)");
            assert!(fast.frame_buffer() == lockstep.frame_buffer(), "{what}: frame {frame}: pixels differ (lockstep)");
            assert!(fast.save_state() == dots.save_state(), "{what}: frame {frame}: state differs");
            // Lines drawn from one block or the other.
            let rows = |picture: &[u16]| picture.chunks(256).map(<[u16]>::to_vec).collect::<Vec<_>>();
            for ((line, b0), b1) in rows(fast.frame_buffer()).iter().zip(rows(&block0)).zip(rows(&block1)) {
                lines[0] += usize::from(*line == b0 && *line != b1);
                lines[1] += usize::from(*line == b1 && *line != b0);
            }
        }
        assert!(lines.iter().all(|&n| n > 40), "{what}: both blocks show ({lines:?} lines)");
    }
}

// ---------------------------------------------------------------------- PAL-ZZ

/// PRG-ROM offsets of the last 8 KiB banks of the PAL-ZZ blocks, which $E000 shows: of blocks
/// 0-2, of block 3 and of blocks 4-7.
const ZZ_LAST_BANKS: [usize; 3] = [7 * 0x2000, 15 * 0x2000, 31 * 0x2000];

/// PAL-ZZ (mapper 37) image of `prg` (256 KiB), as [`qj_cart`] makes them.
fn zz_cart(prg: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&multicart_image(37, prg, true)).unwrap()
}

fn zz_idle_prg() -> Vec<u8> {
    multicart_idle_prg(&ZZ_LAST_BANKS)
}

#[test]
fn zz_block_register_selects_part_of_each_rom() {
    let mut nes = Nes::new(&zz_cart(&zz_idle_prg())).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (37, "PAL-ZZ"));
    // Power-on: block 0, 64 KiB of PRG-ROM whose last two banks are fixed, and the first
    // 128 KiB of CHR-ROM.
    assert_eq!(prg_windows(&nes), [0, 1, 6, 7]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
    // Of R6 = $13 and R7 = $0C, PRG A16 (bit 3) shows only in blocks 4-6; the MMC3's CHR A17
    // (bit 7 of R2 = $C9) is not connected.
    set_bank(&mut nes, 0, 6, 0x13);
    set_bank(&mut nes, 0, 7, 0x0C);
    set_bank(&mut nes, 0, 2, 0xC9);
    assert_eq!(prg_windows(&nes), [3, 4, 6, 7]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 0x49, 5, 6, 7]);
    // Every value, changing the block each time, at addresses all over $6000-$7FFF ($A001 = $80
    // at power-on lets the writes through), with bits 3-7 that do not count.
    for (k, value) in [7u8, 0, 3, 4, 1, 5, 2, 6, 3, 0].into_iter().enumerate() {
        write(&mut nes, 0x6000 + k as u16 * 0x331, value | (k as u8) << 3);
        let prg = match value {
            0..=2 => [3, 4, 6, 7],
            3 => [11, 12, 14, 15],
            4..=6 => [19, 28, 30, 31],
            _ => [27, 28, 30, 31],
        };
        let chr_block = if value >= 4 { 128 } else { 0 };
        assert_eq!(prg_windows(&nes), prg, "block {value}");
        assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 0x49, 5, 6, 7].map(|b| b + chr_block), "block {value}");
        assert_eq!(nes.bus.read_access(0xE000), prg[3], "block {value}: fastmem view follows the switch");
        let view = nes.bus.mapper.chr_view();
        for addr in 0..0x2000u16 {
            assert_eq!(view.read(addr), nes.bus.mapper.ppu_peek(addr), "block {value}: ${addr:04X}");
        }
    }
    // Writes reach the register only while $A001 enables the PRG-RAM and leaves it writable.
    for ctl in [0x00, 0x40, 0xC0, 0x3F] {
        write(&mut nes, 0xA001, ctl);
        write(&mut nes, 0x6000, 7);
        assert_eq!(prg_windows(&nes)[3], 7, "$A001 = {ctl:#04x}");
    }
    write(&mut nes, 0xA001, 0xBF);
    write(&mut nes, 0x7A5A, 0xFB);
    assert_eq!(prg_windows(&nes), [11, 12, 14, 15]);
    let Mapper::Mmc3(board) = &nes.bus.mapper else { panic!() };
    assert_eq!(board.block(), Some(3));
}

#[test]
fn zz_has_no_prg_ram() {
    for nes20 in [true, false] {
        let cart = Cartridge::from_bytes(&multicart_image(37, &zz_idle_prg(), nes20)).unwrap();
        assert_eq!(cart.header.total_prg_ram(), if nes20 { 0 } else { 0x2000 }, "NES 2.0: {nes20}");
        let mut nes = Nes::new(&cart).unwrap();
        // Whatever the header says: the register takes the writes, and cannot be read.
        assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0);
        assert_eq!([0x6000, 0x7FFF].map(|a| nes.bus.arena.access(a)), [Access::None; 2]);
        write(&mut nes, 0x6000, 3);
        assert_eq!(prg_windows(&nes)[3], 15, "NES 2.0: {nes20}");
        assert_eq!([0x6000, 0x7FFF].map(|a| read_with_bus(&mut nes, a, 0x5C)), [0x5C; 2], "open bus");
        assert!(nes.battery_ram().is_empty());
    }
}

#[test]
fn zz_power_and_reset_clear_the_block() {
    let mut nes = Nes::new(&zz_cart(&zz_idle_prg())).unwrap();
    // PRG mode 1, R6 = 5, CHR inversion; block 6.
    set_bank(&mut nes, 0xC0, 6, 5);
    write(&mut nes, 0x6000, 6);
    assert_eq!(prg_windows(&nes), [30, 17, 21, 31]);
    assert_eq!(chr_windows(&nes), [132, 133, 134, 135, 128, 129, 130, 131]);
    // The reset button clears the block register, back to the menu's; the MMC3 keeps its
    // registers.
    nes.reset();
    assert_eq!(prg_windows(&nes), [6, 1, 5, 7]);
    assert_eq!(chr_windows(&nes), [4, 5, 6, 7, 0, 1, 2, 3]);
    write(&mut nes, 0x6000, 3);
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 1, 6, 7]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn zz_save_state_keeps_the_block() {
    let mut nes = Nes::new(&zz_cart(&zz_idle_prg())).unwrap();
    set_bank(&mut nes, 0, 7, 9);
    write(&mut nes, 0x6000, 6);
    let state = nes.save_state();
    let snap = nes.bus.mapper.snapshot();
    assert!(matches!(snap, MapperSnapshot::Zz { block: 6, .. }), "{snap:?}");
    let (prg, chr) = (prg_windows(&nes), chr_windows(&nes));
    write(&mut nes, 0x6000, 0);
    assert_ne!(prg_windows(&nes), prg);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.snapshot(), snap);
    assert_eq!((prg_windows(&nes), chr_windows(&nes)), (prg, chr));
    assert_eq!(nes.bus.read_access(0xA000), 25, "fastmem view rebuilt");
    // The MMC3, NES-QJ and PAL-ZZ do not take each other's states.
    let mut boards = [
        Mapper::new(&cart(&idle_prg(), 0, 0)).unwrap(),
        Mapper::new(&qj_cart(&qj_idle_prg())).unwrap(),
        Mapper::new(&zz_cart(&zz_idle_prg())).unwrap(),
    ];
    let snaps = boards.each_ref().map(Mapper::snapshot);
    for (i, board) in boards.iter_mut().enumerate() {
        for (j, snap) in snaps.iter().enumerate() {
            assert_eq!(board.restore(snap).is_ok(), i == j, "state of board {j} into board {i}");
        }
    }
}

#[test]
fn zz_mid_frame_block_switches_render_like_dot_by_dot() {
    // Writes that reach the register and writes that $A001 keeps from it; bits 0-1 change the
    // PRG block alone, bit 2 the CHR block too, and bits 3-7 nothing.
    let writes: Vec<(u8, u8)> = (0..32u8)
        .map(|k| ([0x80, 0x80, 0xC0, 0x00, 0x80, 0x40, 0x80, 0xBF][usize::from(k % 8)], k.wrapping_mul(0x5B) ^ k >> 1))
        .collect();
    let cart = |ctrl, writes: &[(u8, u8)]| zz_cart(&multicart_render_program(&ZZ_LAST_BANKS, ctrl, writes));
    mid_frame_block_switches("PAL-ZZ", cart, [0, 4], &writes);
}
