//! Mappers 9 and 10 (MMC2, MMC4): PRG banking, the CHR latches and the reads that set them,
//! mirroring, PRG-RAM, header checks, save states, and rendering through the latches, in
//! batches like dot by dot, using synthetic cartridges.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::mmc2::Mmc2State;
use okfc_core::mapper::{Mapper, Mmc2};

/// `JMP $E010`: a CPU that leaves the board alone.
const IDLE: [u8; 3] = [0x4C, 0x10, 0xE0];

/// NES 2.0 image of mapper 9 or 10. `prg_ram` is header byte 10 (the PRG-RAM and PRG-NVRAM
/// shifts); NVRAM sets the battery flag. Without `chr`, the board has 8 KiB of CHR-RAM.
fn image(mapper: u8, prg: &[u8], chr: &[u8], prg_ram: u8) -> Vec<u8> {
    let battery = if prg_ram & 0xF0 != 0 { 0x02 } else { 0 };
    let chr_ram = if chr.is_empty() { 0x07 } else { 0 };
    let (prg_units, chr_units) = ((prg.len() / 0x4000) as u8, (chr.len() / 0x2000) as u8);
    let flags = [mapper << 4 | battery, 0x08 | (mapper & 0xF0)];
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_units, chr_units, flags[0], flags[1], 0, 0, prg_ram, chr_ram];
    img.extend_from_slice(&[0; 4]);
    img.extend_from_slice(prg);
    img.extend_from_slice(chr);
    img
}

fn cart(mapper: u8, prg: &[u8], chr: &[u8], prg_ram: u8) -> Cartridge {
    Cartridge::from_bytes(&image(mapper, prg, chr, prg_ram)).unwrap()
}

/// `len` bytes of PRG-ROM in which each 8 KiB bank starts with its number. The last bank holds
/// `code` at $E010 and the vectors: reset to $E010, NMI and IRQ to an RTI at $E00F.
fn prg(len: usize, code: &[u8]) -> Vec<u8> {
    let mut prg = vec![0xEA; len];
    for (b, bank) in prg.chunks_mut(0x2000).enumerate() {
        bank[0] = b as u8;
    }
    let last = len - 0x2000;
    prg[last + 0x0F] = 0x40;
    prg[last + 0x10..][..code.len()].copy_from_slice(code);
    prg[last + 0x1FFA..].copy_from_slice(&[0x0F, 0xE0, 0x10, 0xE0, 0x0F, 0xE0]);
    prg
}

/// `banks` 4 KiB CHR banks whose every byte is the bank's number.
fn chr_numbered(banks: usize) -> Vec<u8> {
    (0..banks * 0x1000).map(|i| (i / 0x1000) as u8).collect()
}

/// `banks` 4 KiB CHR banks whose tiles are all solid in colour `bank & 3`.
fn chr_solid(banks: usize) -> Vec<u8> {
    (0..banks * 0x1000)
        .map(|i| {
            let (bank, plane) = (i / 0x1000, if i & 8 == 0 { 1 } else { 2 });
            if bank & plane != 0 { 0xFF } else { 0 }
        })
        .collect()
}

/// `banks` 4 KiB CHR banks with a pattern of their own.
fn chr_patterned(banks: usize) -> Vec<u8> {
    (0..banks * 0x1000).map(|i| (i as u32).wrapping_mul(37) as u8 ^ ((i >> 12) as u8).wrapping_mul(11)).collect()
}

fn console(mapper: u8, chr: &[u8]) -> Nes {
    Nes::new(&cart(mapper, &prg(0x20000, &IDLE), chr, 0)).unwrap()
}

fn board(nes: &Nes) -> &Mmc2 {
    match &nes.bus.mapper {
        Mapper::Mmc2(m) => m,
        _ => panic!("not an MMC2/MMC4 board"),
    }
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

/// Bank markers at $8000, $A000, $C000 and $E000.
fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
}

/// Banks of [`chr_numbered`] shown at PPU $0000 and $1000.
fn chr_halves(nes: &Nes) -> [u8; 2] {
    [0x0000, 0x1000].map(|a| nes.bus.mapper.ppu_peek(a))
}

/// A PPU read of the pattern tables, which the latches watch.
fn ppu_read(nes: &mut Nes, addr: u16) -> u8 {
    nes.bus.mapper.ppu_read(addr)
}

#[test]
fn mmc2_switches_8_kib_at_8000() {
    let mut nes = Nes::new(&cart(9, &prg(0x20000, &IDLE), &chr_numbered(32), 0)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (9, "MMC2"));
    assert_eq!(prg_windows(&nes), [0, 13, 14, 15], "power-on: bank 0, then the last three");
    write(&mut nes, 0xA000, 5);
    assert_eq!(prg_windows(&nes), [5, 13, 14, 15]);
    write(&mut nes, 0xAFFF, 0xF7);
    assert_eq!(prg_windows(&nes), [7, 13, 14, 15], "bits 0-3");
    for addr in [0x8000, 0x9FFF, 0xB000, 0xC000, 0xD000, 0xE000, 0xF000] {
        write(&mut nes, addr, 3);
    }
    assert_eq!(prg_windows(&nes), [7, 13, 14, 15], "other registers leave PRG alone");

    // 64 KiB: the bank number wraps, and the last three banks move down.
    let mut small = Nes::new(&cart(9, &prg(0x10000, &IDLE), &chr_numbered(32), 0)).unwrap();
    write(&mut small, 0xA000, 0x0E);
    assert_eq!(prg_windows(&small), [6, 5, 6, 7]);
}

#[test]
fn mmc4_switches_16_kib_at_8000() {
    let mut nes = Nes::new(&cart(10, &prg(0x40000, &IDLE), &chr_numbered(32), 0)).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (10, "MMC4"));
    assert_eq!(prg_windows(&nes), [0, 1, 30, 31], "power-on: bank 0, then the last");
    write(&mut nes, 0xA000, 9);
    assert_eq!(prg_windows(&nes), [18, 19, 30, 31]);
    write(&mut nes, 0xAFFF, 0x1F);
    assert_eq!(prg_windows(&nes), [30, 31, 30, 31], "bits 0-3");

    let mut small = Nes::new(&cart(10, &prg(0x20000, &IDLE), &chr_numbered(32), 0)).unwrap();
    write(&mut small, 0xA000, 0x0B);
    assert_eq!(prg_windows(&small), [6, 7, 14, 15]);
}

#[test]
fn latches_pick_the_chr_banks_after_the_read() {
    for mapper in [9u8, 10] {
        let mut nes = console(mapper, &chr_numbered(32));
        for (addr, bank) in [(0xB000, 1), (0xC000, 2), (0xD000, 3), (0xE000, 4)] {
            write(&mut nes, addr, bank);
        }
        assert_eq!(chr_halves(&nes), [2, 4], "mapper {mapper}: power-on latches hold $FE");

        // Latch 1: the high plane of tile $FD or $FE in the right table, any row.
        assert_eq!(ppu_read(&mut nes, 0x1FD8), 4, "the read itself sees the old bank");
        assert_eq!(chr_halves(&nes), [2, 3]);
        assert_eq!(ppu_read(&mut nes, 0x1FEF), 3);
        assert_eq!(chr_halves(&nes), [2, 4]);
        ppu_read(&mut nes, 0x1FDC);
        assert_eq!(chr_halves(&nes), [2, 3]);
        for addr in [0x1FE0, 0x1FE7, 0x1FD7, 0x1FF8, 0x1FC8, 0x0FF8, 0x0FD0, 0x0FE7] {
            ppu_read(&mut nes, addr);
        }
        assert_eq!(chr_halves(&nes), [2, 3], "low planes and other tiles leave the latches");

        // Latch 0: row 0 of the tiles in the left table on both chips.
        assert_eq!(ppu_read(&mut nes, 0x0FD8), 2);
        assert_eq!(chr_halves(&nes), [1, 3]);
        assert_eq!(ppu_read(&mut nes, 0x0FE8), 1);
        assert_eq!(chr_halves(&nes), [2, 3]);
        // The other rows: only the MMC4.
        ppu_read(&mut nes, 0x0FD9);
        assert_eq!(chr_halves(&nes)[0], if mapper == 10 { 1 } else { 2 }, "mapper {mapper}: $0FD9");
        ppu_read(&mut nes, 0x0FE8);
        ppu_read(&mut nes, 0x0FDF);
        assert_eq!(chr_halves(&nes)[0], if mapper == 10 { 1 } else { 2 }, "mapper {mapper}: $0FDF");
        ppu_read(&mut nes, 0x0FEF);
        assert_eq!(chr_halves(&nes)[0], 2, "mapper {mapper}: $0FEF");

        // Peeks leave the latches alone.
        nes.bus.mapper.ppu_peek(0x1FE8);
        assert_eq!(board(&nes).state().latches, [0xFE, 0xFD]);

        // Five bank bits, wrapped at the CHR size.
        write(&mut nes, 0xD000, 0x3F);
        assert_eq!(chr_halves(&nes), [2, 31]);
        let mut small = console(mapper, &chr_numbered(16));
        write(&mut small, 0xC000, 0x1D);
        assert_eq!(chr_halves(&small)[0], 13);
    }
}

#[test]
fn ppudata_reads_set_the_latches_and_writes_do_not() {
    let mut nes = console(9, &chr_numbered(32));
    write(&mut nes, 0xD000, 3);
    write(&mut nes, 0xE000, 4);
    write(&mut nes, 0x2006, 0x1F);
    write(&mut nes, 0x2006, 0xD8);
    nes.bus.read_access(0x2007);
    assert_eq!(chr_halves(&nes), [0, 3], "a $2007 read of $1FD8");
    write(&mut nes, 0x2006, 0x1F);
    write(&mut nes, 0x2006, 0xE8);
    write(&mut nes, 0x2007, 0x55);
    assert_eq!(chr_halves(&nes), [0, 3], "a $2007 write of $1FE8");
}

#[test]
fn f000_selects_the_mirroring() {
    let mut nes = console(10, &chr_numbered(32));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    for (addr, value, want) in [
        (0xF000, 1, Mirroring::Horizontal),
        (0xFFFF, 0xFE, Mirroring::Vertical),
        (0xF123, 3, Mirroring::Horizontal),
        (0xE000, 0, Mirroring::Horizontal),
    ] {
        write(&mut nes, addr, value);
        assert_eq!(nes.bus.mapper.mirroring(), want, "${addr:04X} = {value}");
    }
}

#[test]
fn prg_ram_as_the_header_says() {
    // The MMC4 boards: 8 KiB, battery-backed on some.
    let mut nes = Nes::new(&cart(10, &prg(0x20000, &IDLE), &chr_numbered(32), 0x70)).unwrap();
    write(&mut nes, 0x6000, 0x12);
    write(&mut nes, 0x7FFF, 0x34);
    write(&mut nes, 0xA000, 3);
    assert_eq!((nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)), (0x12, 0x34));
    let ram = nes.battery_ram();
    assert_eq!((ram.len(), ram[0], ram[0x1FFF]), (0x2000, 0x12, 0x34));

    // Punch-Out!!'s board has none: open bus.
    let mut none = Nes::new(&cart(9, &prg(0x20000, &IDLE), &chr_numbered(32), 0)).unwrap();
    write(&mut none, 0x6000, 0x12);
    none.bus.open_bus = 0x5D;
    assert_eq!(none.bus.read_access(0x6000), 0x5D);
    assert!(none.battery_ram().is_empty());
}

#[test]
fn unsupported_headers_are_rejected() {
    let chr = chr_numbered(32);
    for len in [0x8000, 0x10000, 0x20000] {
        assert!(Mapper::new(&cart(9, &prg(len, &[]), &chr, 0)).is_ok(), "MMC2, {} KiB", len / 1024);
    }
    for len in [0x8000, 0x20000, 0x40000] {
        assert!(Mapper::new(&cart(10, &prg(len, &[]), &chr, 0)).is_ok(), "MMC4, {} KiB", len / 1024);
    }
    for (mapper, len) in [(9, 0x4000), (9, 0x40000), (9, 0x18000), (10, 0x4000), (10, 0x80000)] {
        let err = Mapper::new(&cart(mapper, &prg(len, &[]), &chr, 0)).unwrap_err();
        assert!(err.to_string().contains("PRG-ROM"), "mapper {mapper}, {} KiB: {err}", len / 1024);
    }
    let err = Mapper::new(&cart(9, &prg(0x20000, &[]), &chr_numbered(64), 0)).unwrap_err();
    assert!(err.to_string().contains("MMC2/MMC4 CHR"), "256 KiB: {err}");
}

#[test]
fn save_state_restores_banks_and_latches() {
    let mut nes = console(10, &chr_numbered(32));
    for (addr, value) in [(0xA000, 5), (0xB000, 1), (0xC000, 2), (0xD000, 3), (0xE000, 4), (0xF000, 1)] {
        write(&mut nes, addr, value);
    }
    ppu_read(&mut nes, 0x0FD8);
    let state = nes.save_state();
    let want = Mmc2State { prg_bank: 5, chr_banks: [[1, 2], [3, 4]], mirroring: 1, latches: [0xFD, 0xFE] };
    assert_eq!(board(&nes).state(), &want);
    for (addr, value) in [(0xA000, 2), (0xB000, 7), (0xE000, 8), (0xF000, 0)] {
        write(&mut nes, addr, value);
    }
    ppu_read(&mut nes, 0x0FE8);
    ppu_read(&mut nes, 0x1FD8);
    nes.load_state(&state).unwrap();
    assert_eq!(board(&nes).state(), &want);
    assert_eq!((prg_windows(&nes), chr_halves(&nes)), ([10, 11, 14, 15], [1, 4]));
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    nes.power_on();
    assert_eq!((prg_windows(&nes), chr_halves(&nes)), ([0, 1, 14, 15], [0, 0]));
    assert_eq!(board(&nes).state().latches, [0xFE, 0xFE]);
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = console(9, &[]);
    assert_eq!(nes.bus.mapper.chr_len(), 0x2000);
    // Two 4 KiB banks: latch 0 ($FE at power-on) picks $C000's.
    write(&mut nes, 0xB000, 0);
    write(&mut nes, 0xC000, 1);
    nes.bus.mapper.ppu_write(0x0010, 0x41);
    ppu_read(&mut nes, 0x0FD8);
    nes.bus.mapper.ppu_write(0x0010, 0x40);
    assert_eq!((nes.bus.mapper.chr_peek(0x0010), nes.bus.mapper.chr_peek(0x1010)), (0x40, 0x41));
    let state = nes.save_state();
    nes.bus.mapper.ppu_write(0x0010, 0xEE);
    ppu_read(&mut nes, 0x0FE8);
    nes.load_state(&state).unwrap();
    assert_eq!(nes.bus.mapper.ppu_peek(0x0010), 0x40, "CHR-RAM and latch restored");
}

// ---------------------------------------------------------------------- rendering

/// Palette 0 of the background.
const COLORS: [u8; 4] = [0x0F, 0x16, 0x2A, 0x12];

/// A console with [`chr_solid`] CHR whose registers $B000-$E000 hold `banks`, and the
/// background palette [`COLORS`]. The CPU idles.
fn screen(mapper: u8, banks: [u8; 4]) -> Nes {
    let mut nes = console(mapper, &chr_solid(32));
    for (addr, bank) in [0xB000, 0xC000, 0xD000, 0xE000].into_iter().zip(banks) {
        write(&mut nes, addr, bank);
    }
    for (i, &c) in COLORS.iter().enumerate() {
        poke(&mut nes, 0x3F00 + i as u16, c);
    }
    nes
}

fn poke(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
}

/// Check every pixel of the last frame against `want(x, y)` (a palette index of [`COLORS`]).
fn check_frame(nes: &Nes, what: &str, want: impl Fn(usize, usize) -> usize) {
    for (y, row) in nes.frame_buffer().chunks_exact(256).enumerate() {
        for (x, &pixel) in row.iter().enumerate() {
            assert_eq!(pixel, u16::from(COLORS[want(x, y)]), "{what}: pixel ({x}, {y})");
        }
    }
}

/// Build the console twice and run two frames on the batched renderer and dot by dot, which
/// must agree. Returns the batched one.
fn run_both(make: impl Fn() -> Nes) -> Nes {
    let (mut fast, mut dots) = (make(), make());
    dots.bus.ppu.fast_path = false;
    for _ in 0..2 {
        fast.run_frame();
        dots.run_frame();
    }
    assert!(fast.frame_buffer() == dots.frame_buffer(), "pixels differ from dot by dot");
    assert!(fast.save_state() == dots.save_state(), "state differs from dot by dot");
    fast
}

#[test]
fn tiles_fd_and_fe_switch_the_tiles_after_them() {
    for mapper in [9u8, 10] {
        let nes = run_both(|| {
            // The right table shows colour 1 for latch $FD, colour 2 for $FE.
            let mut nes = screen(mapper, [0, 0, 1, 2]);
            for row in 0..30 {
                poke(&mut nes, 0x2000 + row * 32 + 10, 0xFD);
                poke(&mut nes, 0x2000 + row * 32 + 20, 0xFE);
            }
            write(&mut nes, 0x2000, 0x10); // background from $1000
            write(&mut nes, 0x2001, 0x0A); // background on, left column too
            nes
        });
        // Each line starts with latch $FE, from the line before, and a tile switches the ones
        // after it: it is drawn from the old bank.
        check_frame(&nes, &format!("mapper {mapper}"), |x, _| if (11..=20).contains(&(x / 8)) { 1 } else { 2 });
    }
}

#[test]
fn empty_8x16_sprite_slots_set_latch_1_on_some_lines() {
    for mapper in [9u8, 10] {
        // A $FD tile in column 5, and all sprites below the picture. `ctrl` takes the background
        // from $1000.
        let make = |ctrl: u8| {
            let mut nes = screen(mapper, [0, 0, 1, 2]);
            for row in 0..30 {
                poke(&mut nes, 0x2000 + row * 32 + 5, 0xFD);
            }
            for i in 0..=255 {
                nes.bus.ppu.poke_oam(i, 0xFF);
            }
            write(&mut nes, 0x2000, ctrl);
            write(&mut nes, 0x2001, 0x1E);
            nes
        };
        let nes = run_both(|| make(0x30));
        // The empty slots fetched at the end of lines 7-14 of every 16 set latch 1 to $FE
        // for the start of the next line, up to the $FD tile.
        check_frame(&nes, &format!("mapper {mapper}, 8x16"), |x, y| {
            let fe = y > 0 && (7..=14).contains(&((y - 1) % 16));
            if fe && x / 8 <= 5 { 2 } else { 1 }
        });
        // With 8x8 sprites from $1000, they fetch from $1FF0-$1FFF and leave it.
        let nes = run_both(|| make(0x18));
        check_frame(&nes, &format!("mapper {mapper}, 8x8"), |_, _| 1);
    }
}

/// `$2002` reads that wait for a sprite 0 hit see it when the batched PPU does not run for each
/// one: its forecast of the hit must not trust the CHR banks of the moment. Sprite 0 is
/// transparent in the bank that latch 0 selects while the CPU starts to wait, and opaque in the
/// one that a $FD sprite above it switches to.
#[test]
fn sprite_0_hits_in_a_bank_that_a_latch_switches_to() {
    #[rustfmt::skip]
    let code = [
        0x2C, 0x02, 0x20, 0x70, 0xFB, // E010 BIT $2002 BVS $E010: wait for the flag to clear
        0xA2, 0x00, // LDX #$00
        0xE8, 0x2C, 0x02, 0x20, 0x50, 0xFA, // E017 INX BIT $2002 BVC $E017: count the reads
        0x86, 0x00, 0xE6, 0x01, // STX $00 INC $01
        0x4C, 0x10, 0xE0, // JMP $E010
    ];
    for mapper in [9u8, 10] {
        let make = || {
            let mut nes = Nes::new(&cart(mapper, &prg(0x20000, &code), &chr_solid(32), 0)).unwrap();
            // Left table: opaque for latch $FD, transparent for $FE. Right table: opaque.
            for (addr, bank) in [(0xB000, 3), (0xC000, 0), (0xD000, 1), (0xE000, 1)] {
                write(&mut nes, addr, bank);
            }
            for i in 0..=255 {
                nes.bus.ppu.poke_oam(i, 0xFF);
            }
            // Sprite 0 at line 100, a $FD sprite at line 50 and a $FE one at line 150.
            for (n, [y, tile]) in [[100, 0x01], [50, 0xFD], [150, 0xFE]].into_iter().enumerate() {
                for (k, v) in [y, tile, 0, 100].into_iter().enumerate() {
                    nes.bus.ppu.poke_oam((n * 4 + k) as u8, v);
                }
            }
            write(&mut nes, 0x2000, 0x10); // background from $1000, sprites from $0000
            write(&mut nes, 0x2001, 0x1E);
            nes
        };
        let (mut fast, mut dots) = (make(), make());
        dots.bus.ppu.fast_path = false;
        for frame in 0..6 {
            fast.run_frame();
            dots.run_frame();
            // The batched PPU is behind after the last read, which did not need it.
            fast.bus.sync_ppu();
            dots.bus.sync_ppu();
            assert!(fast.save_state() == dots.save_state(), "mapper {mapper}, frame {frame}: state differs");
        }
        assert!(fast.bus.peek(0x0001) >= 4, "mapper {mapper}: hits seen");
    }
}

/// A program that keeps rewriting every register, the pattern tables and the sprite size
/// through $2000, with background and sprites on, so that the writes land anywhere in the
/// lines.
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
        0x8D, 0x00, 0xC0, 0x49, 0x0B, // STA $C000 EOR #$0B
        0x8D, 0x00, 0xD0, 0x49, 0x16, // STA $D000 EOR #$16
        0x8D, 0x00, 0xE0, 0x8A, // STA $E000 TXA
        0x8D, 0x00, 0xA0, 0x4A, // STA $A000 LSR A
        0x8D, 0x00, 0xF0, 0x8A, // STA $F000 TXA
        0x29, 0x38, 0x8D, 0x00, 0x20, // AND #$38 STA $2000
        0xA0, 0x1D, 0x88, 0xD0, 0xFD, // LDY #$1D: DEY BNE
    ]);
    let [lo, hi] = main.to_le_bytes();
    code.extend([0x4C, lo, hi]);
    code
}

#[test]
fn register_writes_and_latches_render_like_dot_by_dot() {
    for mapper in [9u8, 10] {
        let cart = cart(mapper, &prg(0x20000, &busy_program()), &chr_patterned(32), 0);
        let make = || {
            let mut nes = Nes::new(&cart).unwrap();
            // Tiles $FD and $FE all over both nametables (attributes too), and among the
            // sprites.
            for i in 0..0x800u16 {
                let tile = match (i * 7 + i / 32 * 3) % 13 {
                    0 => 0xFD,
                    5 => 0xFE,
                    _ => i as u8,
                };
                poke(&mut nes, 0x2000 + i, tile);
            }
            for i in 0..32u16 {
                poke(&mut nes, 0x3F00 + i, (i * 5) as u8 & 0x3F);
            }
            for n in 0..64u8 {
                let tile = [0xFD, 0xFE, 0x01, 0xFF, 0xFC][usize::from(n % 5)];
                for (k, v) in [n.wrapping_mul(4), tile, n & 0xC3, n.wrapping_mul(37)].into_iter().enumerate() {
                    nes.bus.ppu.poke_oam(n * 4 + k as u8, v);
                }
            }
            nes
        };
        let (mut fast, mut dots, mut lockstep) = (make(), make(), make());
        dots.bus.ppu.fast_path = false;
        // Caught up at every dot: a write that switched banks without catching the PPU up first
        // would show here.
        lockstep.bus.set_ppu_lockstep(true);
        for frame in 0..8 {
            fast.run_frame();
            dots.run_frame();
            lockstep.run_frame();
            assert!(fast.frame_buffer() == dots.frame_buffer(), "mapper {mapper}, frame {frame}: pixels (dots)");
            assert!(
                fast.frame_buffer() == lockstep.frame_buffer(),
                "mapper {mapper}, frame {frame}: pixels (lockstep)"
            );
            assert!(fast.save_state() == dots.save_state(), "mapper {mapper}, frame {frame}: state differs");
        }
        assert!(board(&fast).state().chr_banks != [[0, 0], [0, 0]], "mapper {mapper}: the loop ran");
    }
}
