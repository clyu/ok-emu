//! Mapper 4 (MMC3): banking, mirroring, PRG-RAM protection, save states, Game Genie patches,
//! and the A12 scanline IRQ. The IRQ forecasts that let the PPU run lazily are checked
//! against a PPU caught up at every dot.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use okfc_core::Nes;
use okfc_core::arena::{Access, Region};
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::clock::ConsoleRegion;
use okfc_core::mapper::Mapper;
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
    for sub in [1, 3, 5] {
        assert!(Mapper::new(&cart(&idle_prg(), sub, 0)).is_err(), "submapper {sub}");
    }
    assert!(Mapper::new(&cart(&idle_prg(), 4, 0)).is_ok());
}

#[test]
fn save_state_restores_banks_and_irq_state() {
    let mut nes = Nes::new(&cart(&idle_prg(), 0, 0)).unwrap();
    for (addr, v) in [(0x8000, 0x46), (0x8001, 3), (0x8000, 0xC2), (0x8001, 25), (0xA000, 1), (0xC000, 9)] {
        write(&mut nes, addr, v);
    }
    write(&mut nes, 0xC001, 0);
    write(&mut nes, 0xE001, 0);
    let state = nes.save_state();
    let snap = nes.bus.mapper.snapshot();
    let (prg, chr) = (prg_windows(&nes), chr_windows(&nes));
    for (addr, v) in [(0x8000, 0x06), (0x8001, 5), (0x8000, 0x02), (0x8001, 1), (0xA000, 0), (0xE000, 0)] {
        write(&mut nes, addr, v);
    }
    assert_ne!(prg_windows(&nes), prg);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.snapshot(), snap);
    assert_eq!((prg_windows(&nes), chr_windows(&nes)), (prg, chr));
    assert_eq!(nes.bus.read_access(0xC000), 3, "fastmem view rebuilt");
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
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
}

/// A program that renders with `ctrl`/`mask`, reloads the IRQ counter with `latch` every
/// vblank, and acknowledges and re-enables the IRQ in its handler (counting IRQs at $12).
/// Returns the image and the IRQ handler address.
fn irq_program(ctrl: u8, mask: u8, latch: u8, flags: u8) -> (Vec<u8>, u16) {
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
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PRG]).branch(BEQ, "main");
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
    (image(&prg, 0, 0), labels["irq"])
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
    let (img, irq) = irq_program(0x08, 0x1E, 20, 0);
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    let (line, dot) = first_irq_after(&mut nes, irq, 3);
    assert_eq!(line, 19);
    assert!((261 + 21..261 + 21 + 3 * 8).contains(&dot), "dot {dot}");

    // Background from $1000, sprites from $0000: clocked at dot 325, plus once more at dot 5 of
    // the pre-render line (A12 was low through vblank), so the IRQ comes one line earlier.
    let (img, irq) = irq_program(0x10, 0x1E, 20, 0);
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    let (line, dot) = first_irq_after(&mut nes, irq, 3);
    let since = (u32::from(line) * 341 + u32::from(dot)) - (18 * 341 + 325);
    assert!((21..21 + 3 * 8).contains(&since), "line {line} dot {dot}");

    // Latch 0: an IRQ on every line.
    let (img, _) = irq_program(0x08, 0x1E, 0, 0);
    let mut nes = Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap();
    while nes.frame_count() < 4 {
        nes.step();
    }
    let before = nes.bus.peek(0x12);
    nes.run_frame();
    assert_eq!(nes.bus.peek(0x12).wrapping_sub(before), 241);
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
    ];
    let mut irqs = 0;
    for &(what, ctrl, mask, latch, flags) in variants {
        let (img, _) = irq_program(ctrl, mask, latch, flags);
        let cart = Cartridge::from_bytes(&img).unwrap();
        compare_with_lockstep(&cart, None, 12, what);
        let mut nes = Nes::new(&cart).unwrap();
        for _ in 0..12 {
            nes.run_frame();
        }
        irqs += u32::from(nes.bus.peek(0x12));
    }
    assert!(irqs > 1000, "the programs should take IRQs ({irqs})");
    let (img, _) = irq_program(0x08, 0x1E, 20, flag::CHR | flag::PALETTE);
    compare_with_lockstep(&Cartridge::from_bytes(&img).unwrap(), Some(ConsoleRegion::Pal), 12, "PAL");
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
