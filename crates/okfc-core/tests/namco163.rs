//! Mapper 19 (Namco 163): PRG and CHR banking, CIRAM in the pattern tables and CHR in the
//! nametables, PRG-RAM write protection, the CPU-cycle IRQ counter (its timing, reading it
//! back, and the lazy counting against a counter clocked in every cycle), the audio channels
//! as the CPU and the speaker see them, battery data and save states. A program that switches
//! banks from its IRQ handler checks the batched renderer against dot-by-dot rendering.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::{Access, Region};
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::namco163::Namco163;
use okfc_core::mapper::{Mapper, MapperSnapshot, Nametable};

/// 8 KiB PRG-ROM banks of the test board (128 KiB).
const PRG_BANKS: usize = 16;
/// 1 KiB CHR-ROM pages (64 KiB).
const CHR_PAGES: usize = 64;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    /// NES 2.0; iNES 1.0 implies 8 KiB of PRG-RAM (battery-backed with the battery flag).
    nes2: bool,
    submapper: u8,
    battery: bool,
    /// NES 2.0 PRG-RAM and PRG-NVRAM sizes in bytes.
    prg_ram: usize,
    prg_nvram: usize,
    /// 8 KiB of CHR-RAM instead of CHR-ROM.
    chr_ram: bool,
}

const INES: Header = Header { nes2: false, submapper: 0, battery: false, prg_ram: 0, prg_nvram: 0, chr_ram: false };
/// Like King of Kings: battery-backed PRG-RAM and chip RAM, loud audio.
const WRAM: Header = Header { nes2: true, submapper: 5, battery: true, prg_ram: 0, prg_nvram: 0x2000, chr_ram: false };
/// Like Famista '90: saves in the chip RAM, no PRG-RAM, no expansion sound.
const CHIP_SAVE: Header = Header { nes2: true, submapper: 2, battery: true, prg_ram: 0, prg_nvram: 0, chr_ram: false };

/// Mapper 19 image with horizontal mirroring in the header: 8 KiB PRG banks starting with
/// their bank number, 1 KiB CHR pages with their number in the first byte and a pattern
/// elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let shift = |size: usize| if size == 0 { 0 } else { (size / 64).trailing_zeros() as u8 };
    let chr_rom = if h.chr_ram { 0 } else { (CHR_PAGES / 8) as u8 };
    let flags6 = 0x30 | u8::from(h.battery) << 1;
    let flags7 = if h.nes2 { 0x18 } else { 0x10 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom, flags6, flags7];
    if h.nes2 {
        let chr_ram = if h.chr_ram { shift(0x2000) } else { 0 };
        img.extend_from_slice(&[h.submapper << 4, 0, shift(h.prg_ram) | shift(h.prg_nvram) << 4, chr_ram, 0, 0, 0, 0]);
    } else {
        img.extend_from_slice(&[0; 8]);
    }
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

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn read(nes: &mut Nes, addr: u16) -> u8 {
    nes.bus.read_access(addr)
}

fn board(nes: &Nes) -> &Namco163 {
    match &nes.bus.mapper {
        Mapper::Namco163(m) => m,
        _ => panic!("not a Namco 163 board"),
    }
}

/// Write a byte of PPU memory through $2006/$2007.
fn ppu_write(nes: &mut Nes, addr: u16, v: u8) {
    write(nes, 0x2006, (addr >> 8) as u8);
    write(nes, 0x2006, addr as u8);
    write(nes, 0x2007, v);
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

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks() {
    let mut nes = console(INES);
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (19, "Namco 163"));
    assert_eq!(prg_windows(&nes), [0, 1, 2, 15], "power-on: banks 0-2, then the last bank");
    write(&mut nes, 0xE000, 5);
    write(&mut nes, 0xE800, 6);
    write(&mut nes, 0xF000, 7);
    assert_eq!(prg_windows(&nes), [5, 6, 7, 15]);
    assert_eq!(read(&mut nes, 0xA000), 6, "fastmem view follows the switch");
    // Bits 0-5 select the bank, which wraps at the bank count, anywhere in the register's $800
    // bytes; bits 6-7 do other things.
    write(&mut nes, 0xE7FF, 0x40 | 20);
    write(&mut nes, 0xEFFF, 0xC0 | 3);
    write(&mut nes, 0xF7FF, 0xC0 | 0x3F);
    assert_eq!(prg_windows(&nes), [4, 3, 15, 15]);
    // Writes elsewhere in $8000-$FFFF switch no PRG bank.
    write(&mut nes, 0x8000, 9);
    write(&mut nes, 0xF800, 9);
    assert_eq!(prg_windows(&nes), [4, 3, 15, 15]);
}

#[test]
fn chr_banks() {
    let mut nes = console(INES);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7]);
    for (i, v) in [40u8, 41, 9, 63, 200, 1, 2, 3].into_iter().enumerate() {
        // Anywhere in the register's $800 bytes.
        write(&mut nes, 0x8000 + 0x800 * i as u16 + (i as u16 * 0x123) % 0x800, v);
    }
    assert_eq!(chr_windows(&nes), [40, 41, 9, 63, 200 % CHR_PAGES as u8, 1, 2, 3]);
    assert!(board(&nes).is_plain());
    let view = nes.bus.mapper.chr_view();
    for addr in 0..0x2000u16 {
        assert_eq!(view.read(addr), ppu_peek(&nes, addr), "${addr:04X}");
        assert_eq!(nes.bus.mapper.ppu_peek(addr), ppu_peek(&nes, addr), "${addr:04X}");
    }
    // CHR-ROM ignores writes.
    let rom = ppu_peek(&nes, 0x0001);
    ppu_write(&mut nes, 0x0001, !rom);
    assert_eq!(nes.bus.mapper.chr_peek(40 * 0x400 + 1), ppu_peek(&nes, 0x0001));
}

#[test]
fn ciram_in_the_pattern_tables() {
    let mut nes = console(INES);
    // Different bytes in the two CIRAM pages (horizontal mirroring at power-on).
    ppu_write(&mut nes, 0x2010, 0xA0);
    ppu_write(&mut nes, 0x2810, 0xA1);
    // With $E800 bits 6-7 clear, values $E0-$FF show CIRAM, bit 0 selecting the page.
    write(&mut nes, 0x8000, 0xE1);
    write(&mut nes, 0xA800, 0xFE);
    assert!(!board(&nes).is_plain());
    assert_eq!((ppu_peek(&nes, 0x0010), ppu_peek(&nes, 0x1410)), (0xA1, 0xA0));
    // PPU writes through such a window land in CIRAM.
    ppu_write(&mut nes, 0x0011, 0x5A);
    assert_eq!(ppu_peek(&nes, 0x2811), 0x5A);
    // $2007 reads see it too (through the read buffer).
    write(&mut nes, 0x2006, 0x14);
    write(&mut nes, 0x2006, 0x10);
    read(&mut nes, 0x2007);
    assert_eq!(read(&mut nes, 0x2007), 0xA0);
    // The board alone cannot read CIRAM.
    assert_eq!(nes.bus.mapper.ppu_peek(0x0010), 0);
    // $E800 bit 6 turns $E0-$FF of the low pattern table into CHR pages, bit 7 those of the
    // high one.
    write(&mut nes, 0xE800, 0x40 | 1);
    assert_eq!((ppu_peek(&nes, 0x0000), ppu_peek(&nes, 0x1410)), (0xE1 % CHR_PAGES as u8, 0xA0));
    write(&mut nes, 0xE800, 0x80 | 1);
    assert_eq!((ppu_peek(&nes, 0x0010), ppu_peek(&nes, 0x1400)), (0xA1, 0xFE % CHR_PAGES as u8));
    write(&mut nes, 0xE800, 0xC0 | 1);
    assert!(board(&nes).is_plain());
}

#[test]
fn chr_in_the_nametables() {
    let mut nes = console(INES);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "from the header at power-on");
    write(&mut nes, 0xC800, 5);
    write(&mut nes, 0xD800, 0xE0);
    let tables: Vec<_> = (0..4).map(|n| nes.bus.mapper.nametable(n)).collect();
    assert_eq!(tables, [Nametable::Ciram(0), Nametable::Board, Nametable::Ciram(1), Nametable::Ciram(0)]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::FourScreen);
    assert_eq!((ppu_peek(&nes, 0x2400), ppu_peek(&nes, 0x3400)), (5, 5), "CHR page 5, mirrored at $3400");
    let rom = ppu_peek(&nes, 0x2401);
    ppu_write(&mut nes, 0x2401, !rom);
    assert_eq!(ppu_peek(&nes, 0x2401), rom, "CHR-ROM ignores writes");
    ppu_write(&mut nes, 0x2C01, 0x3C);
    assert_eq!(ppu_peek(&nes, 0x2001), 0x3C, "$2C00 shows CIRAM page 0");

    // On CHR-RAM, nametables in CHR take writes, and the pattern tables see them.
    let mut ram = console(Header { nes2: true, chr_ram: true, ..INES });
    write(&mut ram, 0xC000, 3);
    ppu_write(&mut ram, 0x2005, 0x42);
    write(&mut ram, 0x8000, 3);
    assert_eq!(ppu_peek(&ram, 0x0005), 0x42);
    assert_eq!(ram.bus.mapper.chr_peek(3 * 0x400 + 5), 0x42);

    for (regs, m) in [
        ([0xE0, 0xE1, 0xE0, 0xE1], Mirroring::Vertical),
        ([0xE2, 0xE4, 0xFF, 0xE1], Mirroring::Horizontal),
        ([0xE0; 4], Mirroring::SingleScreenLow),
        ([0xE1; 4], Mirroring::SingleScreenHigh),
        ([0xE1, 0xE0, 0xE0, 0xE1], Mirroring::FourScreen),
    ] {
        for (n, v) in regs.into_iter().enumerate() {
            write(&mut nes, 0xC000 + 0x800 * n as u16, v);
        }
        assert_eq!(nes.bus.mapper.mirroring(), m, "{regs:02X?}");
    }
}

#[test]
fn prg_ram_write_protection() {
    let mut nes = console(INES);
    assert_eq!(nes.bus.arena.region_len(Region::PrgRam), 0x2000, "iNES 1.0 implies 8 KiB");
    // Which 2 KiB windows of $6000-$7FFF take a write.
    let writable = |nes: &mut Nes| -> [bool; 4] {
        std::array::from_fn(|w| {
            let a = 0x6000 + 0x800 * w as u16 + 7;
            let old = read(nes, a);
            write(nes, a, !old);
            read(nes, a) != old
        })
    };
    assert_eq!(writable(&mut nes), [false; 4], "read-only at power-on");
    assert_eq!(nes.bus.arena.access(0x6000), Access::Read);
    for (v, expected) in [
        (0x40, [true; 4]),
        (0x45, [false, true, false, true]),
        (0x4E, [true, false, false, false]),
        (0x4F, [false; 4]),
        (0x50, [false; 4]),
        (0xC0, [false; 4]),
        (0x00, [false; 4]),
        (0x48, [true, true, true, false]),
    ] {
        write(&mut nes, 0xF800 + u16::from(v) * 3, v);
        assert_eq!(writable(&mut nes), expected, "${v:02X}");
        assert_eq!(board(&nes).prg_ram_writable(0), expected[0], "${v:02X}");
    }

    let mut none = console(CHIP_SAVE);
    assert_eq!(none.bus.arena.region_len(Region::PrgRam), 0);
    write(&mut none, 0xF800, 0x40);
    none.bus.open_bus = 0x5D;
    write(&mut none, 0x6000, 0x12);
    assert_eq!(read(&mut none, 0x6000), 0x5D, "no PRG-RAM: open bus");
}

#[test]
fn unsupported_headers_are_rejected() {
    let base = image(WRAM, &idle_prg());
    let rejected = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut img = base.clone();
        edit(&mut img);
        Mapper::new(&Cartridge::from_bytes(&img).unwrap()).is_err()
    };
    assert!(!rejected(&|_| {}));
    for sub in 0..=5u8 {
        assert!(!rejected(&|img| img[8] = sub << 4), "submapper {sub}");
    }
    assert!(rejected(&|img| img[8] = 6 << 4), "submapper 6");
    // 16 KiB of PRG-RAM.
    assert!(rejected(&|img| img[10] = 0x80));
    // 1 MiB of PRG-ROM: six bank bits reach 512 KiB.
    assert!(rejected(&|img| {
        img[4] = 64;
        img.splice(16..16, vec![0; 0xE0000]);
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
fn irq_asserts_when_the_counter_reaches_7fff() {
    for start in [0x7FFEu16, 0x7FF0, 0x7000, 0x1234, 0] {
        let mut nes = console(INES);
        nes.bus.end_cycle();
        write(&mut nes, 0x5000, start as u8);
        write(&mut nes, 0x5800, (start >> 8) as u8);
        assert_eq!(cycles_until_irq(&mut nes, 1000), None, "${start:04X}: not enabled");
        assert_eq!(counter(&nes), start);
        // The cycles after the write count up; the CPU sees the IRQ at the end of the one that
        // reaches $7FFF.
        write(&mut nes, 0x5800, 0x80 | (start >> 8) as u8);
        assert_eq!(cycles_until_irq(&mut nes, 0x10000), Some(0x8000 - u64::from(start)), "${start:04X}");
    }
    // Enabled at $7FFF, the counter does not count, so it never gets there.
    let mut nes = console(INES);
    write(&mut nes, 0x5000, 0xFF);
    write(&mut nes, 0x5800, 0xFF);
    assert_eq!(cycles_until_irq(&mut nes, 0x10000), None);
}

#[test]
fn irq_stays_asserted_until_a_write_acknowledges_it() {
    let mut nes = console(INES);
    write(&mut nes, 0x5000, 0xF0);
    write(&mut nes, 0x5800, 0xFF);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(16));
    for _ in 0..1000 {
        nes.bus.end_cycle();
    }
    assert!(nes.bus.mapper.irq_line());
    // The counter stopped at $7FFF; reads do not acknowledge.
    assert_eq!([read(&mut nes, 0x5000), read(&mut nes, 0x5FFF)], [0xFF, 0xFF]);
    assert!(nes.bus.mapper.irq_line());
    // Either register's writes do; at $7FFF the counter stays put.
    write(&mut nes, 0x57FF, 0xFF);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 0x10000), None);
    write(&mut nes, 0x5000, 0x00);
    assert_eq!(cycles_until_irq(&mut nes, 0x1000), Some(0x100), "counting again from $7F00");
    write(&mut nes, 0x5800, 0x7F);
    assert!(!nes.bus.mapper.irq_line());
    // Disabled, the counter holds.
    write(&mut nes, 0x5000, 0x80);
    for _ in 0..5000 {
        nes.bus.end_cycle();
    }
    assert_eq!(counter(&nes), 0x7F80);
    assert!(!nes.bus.mapper.irq_line());
}

#[test]
fn counter_reads_back_while_running() {
    let mut nes = console(INES);
    write(&mut nes, 0x5000, 0x34);
    write(&mut nes, 0x5800, 0x80 | 0x12);
    for _ in 0..100 {
        nes.bus.end_cycle();
    }
    // A read sees the counter clocked by its own cycle: 100 clocks after the write's cycle.
    assert_eq!(read(&mut nes, 0x5000), 0x98);
    assert_eq!(read(&mut nes, 0x5800), 0x92, "enable bit and bits 8-14");
    assert_eq!(nes.bus.peek(0x5000), 0x98);
    // Running over a carry.
    for _ in 0..0x68 {
        nes.bus.end_cycle();
    }
    assert_eq!([read(&mut nes, 0x5000), read(&mut nes, 0x5800)], [0x00, 0x93]);
}

// ---------------------------------------------------------------------- audio

/// Write chip RAM through the address and data ports (auto-increment).
fn chip_write(nes: &mut Nes, addr: u8, bytes: &[u8]) {
    write(nes, 0xF800, 0x80 | addr);
    for &b in bytes {
        write(nes, 0x4800, b);
    }
}

fn chip_read(nes: &mut Nes, addr: u8) -> u8 {
    write(nes, 0xF800, addr);
    read(nes, 0x4800)
}

#[test]
fn chip_ram_through_the_data_port() {
    let mut nes = console(INES);
    chip_write(&mut nes, 0x10, &[1, 2, 3]);
    write(&mut nes, 0xF800, 0x10);
    assert_eq!([read(&mut nes, 0x4800), read(&mut nes, 0x4FFF)], [1, 1], "no auto-increment");
    write(&mut nes, 0xFFFF, 0x90);
    assert_eq!([read(&mut nes, 0x4800), read(&mut nes, 0x4800), read(&mut nes, 0x4800)], [1, 2, 3]);
    assert_eq!(nes.bus.peek(0x4800), 0, "peek reads the next byte without moving on");
    assert_eq!(read(&mut nes, 0x4800), 0);
    // Address writes go to the PRG-RAM protection too: $90 leaves PRG-RAM read-only.
    assert_eq!(nes.bus.arena.access(0x6000), Access::Read);
    // They do not switch PRG banks.
    assert_eq!(prg_windows(&nes), [0, 1, 2, 15]);
}

/// Program channel 8 with a 16-sample square wave at `freq`, volume 15, one channel.
fn square_channel(nes: &mut Nes, freq: u16) {
    chip_write(nes, 0x00, &[0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF]);
    chip_write(nes, 0x78, &[freq as u8, 0, (freq >> 8) as u8, 0, 0xF0, 0, 0x00, 0x0F]);
}

fn energy(samples: &[f32]) -> f32 {
    samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32
}

#[test]
fn channels_run_and_the_submapper_says_how_loud() {
    let mut loudness = Vec::new();
    for sub in [2u8, 3, 4, 5] {
        let mut nes = console(Header { nes2: true, submapper: sub, ..INES });
        square_channel(&mut nes, 0x2000);
        nes.run_frame();
        let quiet = energy(&nes.take_audio());
        // The phase holds while the sound is off (power-on).
        assert_eq!(chip_read(&mut nes, 0x7B), 0, "submapper {sub}: disabled at power-on");
        write(&mut nes, 0xE000, 0x00);
        for _ in 0..20 {
            nes.run_frame();
        }
        let phase = chip_read(&mut nes, 0x7B);
        nes.run_frame();
        // The channels run, heard or not: games can read the phase back.
        assert_ne!(chip_read(&mut nes, 0x7B), phase, "submapper {sub}: the phase moves");
        nes.take_audio();
        for _ in 0..10 {
            nes.run_frame();
        }
        let e = energy(&nes.take_audio());
        assert!(quiet < 1e-9, "submapper {sub}: silent before ({quiet})");
        loudness.push(e);
        // $E000 bit 6 stops the updates.
        write(&mut nes, 0xE000, 0x40);
        let held = chip_read(&mut nes, 0x7B);
        nes.run_frame();
        assert_eq!(chip_read(&mut nes, 0x7B), held, "submapper {sub}: stopped");
    }
    assert!(loudness[0] < 1e-9, "submapper 2 has no expansion sound ({})", loudness[0]);
    assert!(loudness[1] > 1e-4 && loudness[1] < loudness[2] && loudness[2] < loudness[3], "{loudness:?}");
}

// ---------------------------------------------------------------------- battery

#[test]
fn battery_keeps_the_chip_ram_and_the_prg_ram() {
    // Saves in the chip RAM, no PRG-RAM: the battery data is the 128 bytes.
    let mut nes = console(CHIP_SAVE);
    assert_eq!(nes.battery_ram(), vec![0; 128]);
    chip_write(&mut nes, 0x00, &[0x12, 0x34]);
    let mut expected = vec![0; 128];
    expected[..2].copy_from_slice(&[0x12, 0x34]);
    assert_eq!(nes.battery_ram(), expected);
    nes.power_on();
    assert_eq!(nes.battery_ram(), expected, "kept over a power cycle");
    let state = nes.save_state();
    nes.load_battery_ram(&[0x5A; 200]);
    assert_eq!(nes.battery_ram(), vec![0x5A; 128], "bytes past the chip RAM are ignored");
    assert_eq!(chip_read(&mut nes, 0x7F), 0x5A);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.battery_ram(), expected, "save state");

    // With PRG-NVRAM: the PRG-RAM, then the chip RAM.
    let mut wram = console(WRAM);
    write(&mut wram, 0xF800, 0x40);
    write(&mut wram, 0x6000, 0x99);
    chip_write(&mut wram, 0x05, &[0x77]);
    let data = wram.battery_ram();
    assert_eq!((data.len(), data[0], data[0x2005]), (0x2000 + 128, 0x99, 0x77));
    // iNES 1.0 with the battery flag: 8 KiB of PRG-NVRAM, and the chip RAM.
    assert_eq!(console(Header { battery: true, ..INES }).battery_ram().len(), 0x2000 + 128);
    // The deprecated submapper 1 has a battery for the chip RAM whatever the flag says.
    assert_eq!(console(Header { nes2: true, submapper: 1, ..INES }).battery_ram().len(), 128);

    // Without a battery there is no battery data, and the chip RAM is cleared at power-on.
    let mut plain = console(INES);
    assert!(plain.battery_ram().is_empty());
    chip_write(&mut plain, 0x00, &[0x12]);
    plain.power_on();
    assert_eq!(chip_read(&mut plain, 0x00), 0);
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
const INC_ZP: u8 = 0xE6;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler starts the counter again from $7F00 + the reload value (several IRQs
    /// per frame).
    pub const REARM: u8 = 0x01;
    /// The IRQ handler switches pattern windows between CHR and CIRAM, a nametable between
    /// CIRAM and CHR, and the $E800 CIRAM enables (the picture depends on the IRQ timing).
    pub const BANKS: u8 = 0x02;
    /// The main loop reads the running counter and drives the chip RAM ports and the sound.
    pub const PORTS: u8 = 0x04;
}

/// A program that renders, with CIRAM in the first pattern window of the background and of the
/// sprites, and CHR in the nametable that shows in the lower half of the screen. Its NMI handler starts the IRQ counter at `start`; IRQs are counted at $12
/// (frames at $11). Its main loop stores what it reads from the board at $0300-$0302.
fn irq_program(h: Header, start: u16, reload: u8, flags: u8) -> Cartridge {
    const CFG: u16 = 0xFFF0; // start low, start high, reload, flags
    const WINDOW0: u16 = 0xFFE0;
    let mut a = Asm::new(0xE010);
    a.label("reset").op(&[0x78, 0xD8, 0xA2, 0xFF, 0x9A]); // SEI CLD LDX #$FF TXS
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2000).abs(STA_ABS, 0x2001);
    a.op(&[LDA_IMM, 0x40]).abs(STA_ABS, 0x4017); // no APU frame IRQ
    a.label("vbl1").abs(BIT_ABS, 0x2002).branch(BPL, "vbl1");
    a.label("vbl2").abs(BIT_ABS, 0x2002).branch(BPL, "vbl2");
    // Nametables: CIRAM 0, CIRAM 1, CHR page 5, CIRAM 0.
    for (reg, v) in [(0xC000u16, 0xE0u8), (0xC800, 0xE1), (0xD000, 0x05), (0xD800, 0xE0)] {
        a.op(&[LDA_IMM, v]).abs(STA_ABS, reg);
    }
    a.op(&[LDA_IMM, 0x01]).abs(STA_ABS, 0xE800); // PRG bank 1, CIRAM enabled in both halves
    a.op(&[0xA2, 0x00]); // LDX #0
    a.label("oam").abs(0xBD, 0xFE00).abs(STA_ABS_X, 0x0200).op(&[0xE8]).branch(BNE, "oam");
    // A palette of distinct colours, so that the picture shows which tiles were fetched.
    a.op(&[LDA_IMM, 0x3F]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA2, 0x00]);
    a.label("pal").op(&[0x8A]).abs(STA_ABS, 0x2007).op(&[0xE8, 0xE0, 0x20]).branch(BNE, "pal");
    // Fill CIRAM ($2000 and $2400) with tiles 0-255 (and varied attributes).
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x08, 0xA2, 0x00]); // LDY #8 LDX #0: 8 x 256 bytes
    a.label("nt").op(&[0x8A]).abs(STA_ABS, 0x2007); // TXA
    a.op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt"); // INX, DEY
    a.op(&[LDA_IMM, 0xE1]).abs(STA_ABS, 0x8000); // background tiles 0-63 from CIRAM page 1
    a.op(&[LDA_IMM, 0xE0]).abs(STA_ABS, 0xA000); // sprite tiles 0-63 from CIRAM page 0
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000); // NMI on, sprites at $1000
    a.op(&[LDA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI

    a.label("main").op(&[INC_ZP, 0x10]);
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::PORTS]).branch(BEQ, "main");
    a.abs(LDA_ABS, 0x5000).abs(STA_ABS, 0x0300);
    a.abs(LDA_ABS, 0x5800).abs(STA_ABS, 0x0301);
    // Chip RAM: one byte of channel 8's frequency, read back the phase; sound on and off.
    a.op(&[LDA_IMM, 0xF8]).abs(STA_ABS, 0xF800).op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0x4800);
    a.op(&[LDA_IMM, 0x7B]).abs(STA_ABS, 0xF800).abs(LDA_ABS, 0x4800).abs(STA_ABS, 0x0302);
    a.op(&[LDA_ZP, 0x10, AND_IMM, 0x40, ORA_IMM, 0x0F]).abs(STA_ABS, 0xE000);
    a.jump("main");

    a.label("nmi").op(&[0x48, INC_ZP, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    // Scrolled down by half a screen: the lower half shows nametable 2 (CHR).
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).op(&[LDA_IMM, 120]).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000);
    a.op(&[LDA_IMM, 0xE1]).abs(STA_ABS, 0x8000).op(&[LDA_IMM, 0x05]).abs(STA_ABS, 0xD000);
    a.op(&[LDA_IMM, 0x01]).abs(STA_ABS, 0xE800);
    a.abs(LDA_ABS, CFG).abs(STA_ABS, 0x5000).abs(LDA_ABS, CFG + 1).op(&[ORA_IMM, 0x80]).abs(STA_ABS, 0x5800);
    a.op(&[0x68, 0x40]); // PLA RTI

    a.label("irq").op(&[0x48, 0x8A, 0x48, INC_ZP, 0x12]); // PHA TXA PHA INC $12
    a.abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::REARM]).branch(BEQ, "ack");
    a.abs(LDA_ABS, CFG + 2).abs(STA_ABS, 0x5000).op(&[LDA_IMM, 0xFF]).abs(STA_ABS, 0x5800);
    a.jump("banks");
    // Acknowledge; the counter stays at $7FFF.
    a.label("ack").op(&[LDA_IMM, 0xFF]).abs(STA_ABS, 0x5000);
    a.label("banks").abs(LDA_ABS, CFG + 3).op(&[AND_IMM, flag::BANKS]).branch(BEQ, "done");
    // Window 0 from a table: CIRAM pages (CHR while $E800 bit 6 is set) and CHR pages.
    a.op(&[LDA_ZP, 0x12, AND_IMM, 0x07, 0xAA]).abs(0xBD, WINDOW0).abs(STA_ABS, 0x8000); // TAX LDA t,X
    // Nametable 2: CHR page 0-3, or CIRAM page 1.
    a.op(&[LDA_ZP, 0x12, AND_IMM, 0x03]).abs(STA_ABS, 0xD000);
    a.op(&[LDA_ZP, 0x12, AND_IMM, 0x04]).branch(BEQ, "e800");
    a.op(&[LDA_IMM, 0xE1]).abs(STA_ABS, 0xD000);
    // The CIRAM enables from bits 3-4 of the IRQ count.
    a.label("e800").op(&[LDA_ZP, 0x12, AND_IMM, 0x18, 0x0A, 0x0A, 0x0A, ORA_IMM, 0x01]).abs(STA_ABS, 0xE800);
    a.label("done").op(&[0x68, 0xAA, 0x68, 0x40]); // PLA TAX PLA RTI
    let (code, labels) = a.finish();

    let mut prg = idle_prg();
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last + 0x10..last + 0x10 + code.len()].copy_from_slice(&code);
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8, (i * 13) as u8];
        prg[last + 0x1E00 + i * 4..][..4].copy_from_slice(&s);
    }
    prg[last + 0x1FE0..][..8].copy_from_slice(&[0xE1, 0x04, 0xE0, 0x05, 0xE3, 0x06, 0xE2, 0x07]);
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
    let MapperSnapshot::Namco163 { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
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
        let ram = |n: &Nes| n.bus.arena.region_dump(Region::Ram);
        assert!(ram(&lazy) == ram(&slow), "{what}: frame {frame}: RAM differs");
        assert_eq!(board_view(&lazy), board_view(&slow), "{what}: frame {frame}: board differs");
        assert!(lazy.frame_buffer() == slow.frame_buffer(), "{what}: frame {frame}: pixels differ");
        irqs |= lazy.bus.peek(0x12) != 0;
    }
    irqs
}

/// The IRQ program variants: description, IRQ counter start, reload, flags.
const VARIANTS: &[(&str, u16, u8, u8)] = &[
    ("one IRQ per frame", 0x7FFF - 6000, 0, flag::BANKS),
    ("re-armed", 0x7FFF - 2000, 0x60, flag::REARM | flag::BANKS),
    ("IRQ storm", 0x7FF0, 0xF8, flag::REARM | flag::BANKS),
    ("ports", 0x7FFF - 9000, 0x20, flag::REARM | flag::BANKS | flag::PORTS),
    ("CIRAM patterns throughout", 0x7FFF - 5000, 0x10, flag::REARM | flag::PORTS),
];

#[test]
fn lazy_counter_matches_one_clocked_every_cycle() {
    for &(what, start, reload, flags) in VARIANTS {
        assert!(compare_with_lockstep(&irq_program(WRAM, start, reload, flags), 8, what), "{what}: no IRQs");
    }
}

#[test]
fn batched_rendering_matches_dot_by_dot() {
    for &(what, start, reload, flags) in VARIANTS {
        let cart = irq_program(WRAM, start, reload, flags);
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

#[test]
fn irq_program_sees_the_board() {
    let cart = irq_program(WRAM, 0x7FFF - 6000, 0, flag::BANKS | flag::PORTS);
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    let (frames, irqs) = (nes.bus.peek(0x11), nes.bus.peek(0x12));
    assert!(frames >= 6 && irqs.abs_diff(frames) <= 1, "one IRQ per frame: frames {frames}, IRQs {irqs}");
    // After its IRQ the counter waits at $7FFF, enabled, until the next NMI starts it.
    assert_eq!([nes.bus.peek(0x0300), nes.bus.peek(0x0301)], [0xFF, 0xFF]);
    // The pictures differ with the bank switches.
    let plain = irq_program(WRAM, 0x7FFF - 6000, 0, flag::PORTS);
    let mut other = Nes::new(&plain).unwrap();
    for _ in 0..10 {
        other.run_frame();
    }
    assert!(nes.frame_buffer() != other.frame_buffer());
}

#[test]
fn save_state_keeps_the_counter_and_the_channels() {
    let cart = irq_program(WRAM, 0x7FFF - 2500, 0x40, flag::REARM | flag::BANKS | flag::PORTS);
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..3 {
        nes.run_frame();
    }
    // In the middle of a frame, with the counter and the channels running.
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
        assert!(nes.frame_buffer() == loaded.frame_buffer(), "frame {frame}");
    }
}
