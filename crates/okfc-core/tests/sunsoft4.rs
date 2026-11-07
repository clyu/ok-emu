//! Mapper 68 (Sunsoft-4): PRG and CHR banking with the registers' A12-A15 decoding, the
//! nametables in CIRAM and in CHR-ROM for every mirroring, PRG-RAM enable, Nantettatte!!
//! Baseball's option ROM and licensing timer (to the cycle, and as the game checks it), header
//! checks and save states, using synthetic cartridges. A program that switches the CHR banks,
//! the nametable banks and the nametable mode while the PPU renders checks the batched
//! renderer against dot-by-dot rendering.

use okfc_core::Nes;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::sunsoft4::{LICENSE_CYCLES, Sunsoft4};
use okfc_core::mapper::{Mapper, MapperSnapshot, Nametable, PpuPage};

/// NES 2.0 mapper 68 image of `submapper` with `prg` and `chr_kib` KiB of CHR-ROM whose 1 KiB
/// pages hold their number (mod 256) in the first byte and a pattern elsewhere; with
/// `prg_ram`, 8 KiB of battery-backed PRG-RAM, like Nantettatte!! Baseball and Maharaja.
fn image(prg: &[u8], chr_kib: usize, submapper: u8, prg_ram: bool) -> Vec<u8> {
    let flags6 = 0x40 | u8::from(prg_ram) << 1;
    let nvram = if prg_ram { 0x70 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, (chr_kib / 8) as u8, flags6, 0x48];
    img.extend_from_slice(&[submapper << 4, 0, nvram, 0, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    for page in 0..chr_kib {
        img.push(page as u8);
        img.extend((1..0x400u32).map(|i| (i.wrapping_mul(29) ^ (i >> 4) ^ (page as u32 * 13)) as u8));
    }
    img
}

/// `banks` 16 KiB banks, each starting with its number, the last one with `code` at $E000
/// and vectors to it (NMI and IRQ to an RTI after it).
fn prg(banks: usize, code: &[u8]) -> Vec<u8> {
    let mut prg = vec![0xEA; banks * 0x4000];
    for b in 0..banks {
        prg[b * 0x4000] = b as u8;
    }
    let fixed = &mut prg[(banks - 1) * 0x4000..];
    let rti = 0xE000 + code.len() as u16;
    fixed[0x2000..][..code.len()].copy_from_slice(code);
    fixed[usize::from(rti) - 0xC000] = 0x40;
    let [lo, hi] = rti.to_le_bytes();
    fixed[0x3FFA..].copy_from_slice(&[lo, hi, 0x00, 0xE0, lo, hi]);
    prg
}

/// The 16 KiB of an option ROM: $A0 first, "SUNSOFT" at $3FF8 (where the game looks for it)
/// and a pattern elsewhere.
fn option_rom() -> Vec<u8> {
    let mut rom: Vec<u8> = (0..0x4000u32).map(|i| (i.wrapping_mul(7) ^ (i >> 5)) as u8 | 0x80).collect();
    rom[0] = 0xA0;
    rom[0x3FF8..0x3FFF].copy_from_slice(b"SUNSOFT");
    rom
}

/// An idle loop at $E000.
const IDLE: [u8; 3] = [0x4C, 0x00, 0xE0];

/// Like After Burner: 128 KiB of PRG-ROM, 256 KiB of CHR-ROM, no PRG-RAM.
fn after_burner() -> Nes {
    Nes::new(&Cartridge::from_bytes(&image(&prg(8, &IDLE), 256, 0, false)).unwrap()).unwrap()
}

/// Nantettatte!! Baseball with the option ROM of a sub-cartridge after its 128 KiB, running
/// `code`.
fn with_option_rom(code: &[u8]) -> Nes {
    let mut p = prg(8, code);
    p.extend(option_rom());
    Nes::new(&Cartridge::from_bytes(&image(&p, 128, 1, true)).unwrap()).unwrap()
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &Sunsoft4 {
    match &nes.bus.mapper {
        Mapper::Sunsoft4(m) => m,
        _ => panic!("not a Sunsoft-4 board"),
    }
}

/// PPU memory as the PPU sees it.
fn ppu_peek(nes: &Nes, addr: u16) -> u8 {
    nes.bus.ppu.peek_vram(&nes.bus.mapper, addr)
}

/// CHR page (mod 256) visible in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|i| ppu_peek(nes, i as u16 * 0x400))
}

/// A CPU read as the CPU makes it, open bus included.
fn read(nes: &mut Nes, addr: u16) -> u8 {
    nes.bus.read_access(addr)
}

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks_and_the_fixed_bank() {
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(&prg(16, &IDLE), 256, 0, false)).unwrap()).unwrap();
    assert_eq!((nes.bus.mapper.number(), nes.bus.mapper.name()), (68, "Sunsoft-4"));
    for bank in 0..16u8 {
        // Anywhere in $F000-$FFFF; bits 5-7 are ignored.
        write(&mut nes, 0xF000 | (u16::from(bank) * 0x0111), bank | 0xE0);
        assert_eq!((nes.bus.peek(0x8000), nes.bus.peek(0xC000)), (bank, 15), "bank {bank}");
    }
    // 128 KiB keep three bits.
    let mut nes = after_burner();
    write(&mut nes, 0xF000, 0x0D);
    assert_eq!((nes.bus.peek(0x8000), nes.bus.peek(0xC000)), (5, 7));
    assert_eq!(board(&nes).prg_bank(0), Some(5));
}

#[test]
fn chr_banks_are_2_kib() {
    let mut nes = after_burner();
    // Each register anywhere in its 4 KiB; 256 KiB keep seven bits.
    write(&mut nes, 0x8ABC, 0x05);
    write(&mut nes, 0x9FFF, 0x7F);
    write(&mut nes, 0xA123, 0x80);
    write(&mut nes, 0xB000, 0x41);
    assert_eq!(chr_windows(&nes), [10, 11, 254, 255, 0, 1, 130, 131]);
    assert_eq!((0..4).map(|w| board(&nes).chr_bank(w)).collect::<Vec<_>>(), [5, 127, 0, 65]);
    // The nametable registers and $E000 leave the pattern tables alone.
    write(&mut nes, 0xC000, 0x33);
    write(&mut nes, 0xE000, 0x13);
    assert_eq!(chr_windows(&nes), [10, 11, 254, 255, 0, 1, 130, 131]);
}

#[test]
fn nametables_follow_the_mirroring_in_ciram_and_in_chr_rom() {
    let mut nes = after_burner();
    // Bit 7 is ignored and taken as set.
    write(&mut nes, 0xC000, 0x05);
    write(&mut nes, 0xDFFF, 0x87);
    let layouts = [
        (Mirroring::Vertical, [0u8, 1, 0, 1]),
        (Mirroring::Horizontal, [0, 0, 1, 1]),
        (Mirroring::SingleScreenLow, [0; 4]),
        (Mirroring::SingleScreenHigh, [1; 4]),
    ];
    for (control, (mirroring, pages)) in layouts.into_iter().enumerate() {
        let control = control as u8;
        // Bits other than 0-1 and 4 are ignored.
        write(&mut nes, 0xE000, control | 0xEC);
        assert_eq!(nes.bus.mapper.mirroring(), mirroring, "${control:02X}");
        for (n, page) in pages.into_iter().enumerate() {
            assert_eq!(nes.bus.mapper.nametable(n as u16), Nametable::Ciram(page), "${control:02X}: nametable {n}");
        }
        assert!(nes.bus.mapper.paged_view().is_none());

        write(&mut nes, 0xE000, control | 0x10);
        assert_eq!(nes.bus.mapper.mirroring(), mirroring, "${control:02X} in CHR-ROM");
        for (n, page) in pages.into_iter().enumerate() {
            let chr = [0x85u8, 0x87][usize::from(page)];
            let addr = 0x2000 + n as u16 * 0x400;
            assert_eq!(nes.bus.mapper.nametable(n as u16), Nametable::Board, "${control:02X}: nametable {n}");
            assert_eq!(ppu_peek(&nes, addr), chr, "${control:02X}: nametable {n}");
            assert_eq!(ppu_peek(&nes, addr + 0x1000), chr, "${control:02X}: nametable {n} at $3xxx");
            assert_eq!(board(&nes).ppu_page(8 + n), PpuPage::Chr(u32::from(chr) * 0x400));
        }
        assert!(nes.bus.mapper.paged_view().is_some());
    }

    // The PPU cannot write CHR-ROM; CIRAM keeps its contents in the meantime.
    write(&mut nes, 0xE000, 0x00);
    write(&mut nes, 0x2006, 0x20);
    write(&mut nes, 0x2006, 0x10);
    write(&mut nes, 0x2007, 0x5A);
    write(&mut nes, 0xE000, 0x10);
    write(&mut nes, 0x2006, 0x20);
    write(&mut nes, 0x2006, 0x10);
    write(&mut nes, 0x2007, 0xA5);
    assert_eq!(nes.bus.mapper.chr_peek(0x85 * 0x400 + 0x10), ppu_peek(&nes, 0x2010));
    assert_ne!(ppu_peek(&nes, 0x2010), 0xA5);
    write(&mut nes, 0xE000, 0x00);
    assert_eq!(ppu_peek(&nes, 0x2010), 0x5A);

    // With 128 KiB of CHR-ROM, the forced bit 7 falls outside: the banks wrap.
    let mut small = Nes::new(&Cartridge::from_bytes(&image(&prg(8, &IDLE), 128, 0, false)).unwrap()).unwrap();
    write(&mut small, 0xD000, 0x09);
    write(&mut small, 0xE000, 0x13);
    assert_eq!(ppu_peek(&small, 0x2000), 0x09);
}

#[test]
fn prg_ram_follows_f000_bit_4() {
    let mut nes = with_option_rom(&IDLE);
    write(&mut nes, 0xF000, 0x18);
    write(&mut nes, 0x6123, 0x42);
    assert_eq!(read(&mut nes, 0x6123), 0x42);
    // Disabled: open bus, and writes are lost.
    write(&mut nes, 0xF000, 0x08);
    nes.bus.open_bus = 0x61;
    assert_eq!(read(&mut nes, 0x6123), 0x61);
    write(&mut nes, 0x6123, 0x99);
    write(&mut nes, 0xF000, 0x18);
    assert_eq!(read(&mut nes, 0x6123), 0x42);
    // The battery keeps all of it.
    assert_eq!(nes.bus.mapper.battery_prg_ram(0x2000), 0..0x2000);

    // A board without PRG-RAM: open bus either way.
    let mut nes = after_burner();
    write(&mut nes, 0xF000, 0x10);
    write(&mut nes, 0x6000, 0x42);
    nes.bus.open_bus = 0x60;
    assert_eq!(read(&mut nes, 0x6000), 0x60);
}

// ---------------------------------------------------------------------- option ROM

#[test]
fn bit_3_selects_the_internal_rom_or_the_option_rom() {
    let mut nes = with_option_rom(&IDLE);
    assert_eq!(nes.bus.mapper.name(), "Sunsoft-4 (NTB-ROM)");
    for bank in 0..8u8 {
        write(&mut nes, 0xF000, 0x08 | bank);
        assert_eq!((read(&mut nes, 0x8000), read(&mut nes, 0xC000)), (bank, 7), "internal bank {bank}");
    }
    // Three bank bits: bit 3 is the ROM select, and the fixed bank stays internal.
    write(&mut nes, 0xF000, 0x0F);
    assert_eq!(board(&nes).prg_bank(0), Some(7));
    write(&mut nes, 0x6000, 0x00);
    for bank in 0..8u8 {
        write(&mut nes, 0xF000, bank);
        // The 16 KiB repeat in every bank.
        assert_eq!((read(&mut nes, 0x8000), read(&mut nes, 0xBFF8)), (0xA0, b'S'), "option bank {bank}");
        assert_eq!(read(&mut nes, 0xC000), 7);
        assert_eq!(board(&nes).prg_bank(0), Some(8));
    }
}

#[test]
fn the_option_rom_answers_until_the_licensing_timer_runs_out() {
    let mut nes = with_option_rom(&IDLE);
    write(&mut nes, 0xF000, 0x00);
    nes.bus.open_bus = 0x80;
    // At power-on the timer has run out.
    assert_eq!(read(&mut nes, 0x8000), 0x80);
    // A write with PRG-RAM enabled reaches the RAM, not the licensing chip.
    write(&mut nes, 0xF000, 0x10);
    write(&mut nes, 0x7FFF, 0x00);
    write(&mut nes, 0xF000, 0x00);
    assert_eq!(read(&mut nes, 0x8000), 0x80);

    // Anywhere in $6000-$7FFF with PRG-RAM disabled.
    write(&mut nes, 0x7123, 0x00);
    assert_eq!(read(&mut nes, 0x8000), 0xA0, "in the write's cycle");
    for _ in 0..LICENSE_CYCLES - 1 {
        nes.bus.end_cycle();
    }
    assert_eq!(read(&mut nes, 0xBFF8), b'S', "{} cycles after the write", LICENSE_CYCLES - 1);
    // The debugger sees the contents whatever the timer.
    nes.bus.end_cycle();
    assert_eq!(read(&mut nes, 0xBFF8), 0x80, "{LICENSE_CYCLES} cycles after the write");
    assert_eq!(nes.bus.peek(0xBFF8), b'S');

    // Each write starts the timer again, and switching the ROMs leaves it running.
    write(&mut nes, 0x6000, 0x00);
    for _ in 0..1000 {
        nes.bus.end_cycle();
    }
    write(&mut nes, 0xF000, 0x08);
    write(&mut nes, 0x6000, 0x00);
    for _ in 0..LICENSE_CYCLES - 500 {
        nes.bus.end_cycle();
    }
    write(&mut nes, 0xF000, 0x00);
    assert_eq!(read(&mut nes, 0x8000), 0xA0);

    // Save states keep it.
    let state = nes.save_state();
    let left = board(&nes).state().license_until - nes.cycles();
    for _ in 0..left {
        nes.bus.end_cycle();
    }
    assert_eq!(read(&mut nes, 0x8000), 0x80);
    nes.load_state(&state).unwrap();
    assert_eq!(read(&mut nes, 0x8000), 0xA0, "after loading the state");
    nes.power_on();
    write(&mut nes, 0xF000, 0x00);
    nes.bus.open_bus = 0x80;
    assert_eq!(read(&mut nes, 0x8000), 0x80, "after power-on");
}

/// A check like the game's: select the option ROM, restart the timer, wait, and read the
/// signature in rounds of 61 cycles, counting down X from $FF, until a read misses. The
/// number of rounds that saw it all ends up at $0300.
fn license_check() -> Vec<u8> {
    let mut c = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x8D, 0x00, 0xF0, // LDA #$00 STA $F000: option ROM, PRG-RAM disabled
        0x8D, 0x00, 0x60, // STA $6000
        0xA2, 0x47, // LDX #$47
        0xA0, 0x00, // E00F: LDY #$00
        0x88, 0xD0, 0xFD, // E011: DEY BNE $E011
        0xEA, 0xEA, 0xEA, 0xEA, 0xEA, // NOP x5
        0xCA, 0xD0, 0xF3, // DEX BNE $E00F
        0xA2, 0xFF, // LDX #$FF
    ];
    // E01E: 7 x (LDA $BFF8+i CMP #sig[i] BNE miss), DEX, BNE E01E.
    for (i, &b) in b"SUNSOFT".iter().enumerate() {
        let miss = 0x2D - 7 * i as u8;
        c.extend([0xAD, 0xF8 + i as u8, 0xBF, 0xC9, b, 0xD0, miss]);
    }
    c.extend([0xCA, 0xD0, 0xCC]); // DEX BNE $E01E
    // E052: miss: STX $0300, then idle.
    c.extend([0x8E, 0x00, 0x03, 0x4C, 0x55, 0xE0]);
    c
}

#[test]
fn the_signature_disappears_in_the_rounds_the_game_expects() {
    let code = license_check();
    assert_eq!(code[0x52..0x55], [0x8E, 0x00, 0x03]);
    let mut nes = with_option_rom(&code);
    nes.bus.write_access(0x0300, 0xEE);
    for _ in 0..10 {
        nes.run_frame();
    }
    // The miss came in the 255th round, with X at 1: the game's window.
    assert_eq!(nes.bus.peek(0x0300), 1, "X at the miss");

    // Without the sub-cartridge, the first read misses.
    let mut alone = Nes::new(&Cartridge::from_bytes(&image(&prg(8, &code), 128, 1, true)).unwrap()).unwrap();
    for _ in 0..10 {
        alone.run_frame();
    }
    assert_eq!(alone.bus.peek(0x0300), 0xFF, "X at the miss, without the option ROM");
    assert!(!alone.bus.mapper.counts_cpu_cycles());
}

#[test]
fn the_cartridge_alone_has_open_bus_in_the_option_slot() {
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(&prg(8, &IDLE), 128, 1, true)).unwrap()).unwrap();
    write(&mut nes, 0xF000, 0x00);
    write(&mut nes, 0x6000, 0x00);
    nes.bus.open_bus = 0xBF;
    assert_eq!((read(&mut nes, 0x8000), read(&mut nes, 0xBFF8)), (0xBF, 0xBF));
    assert_eq!(board(&nes).prg_bank(0), None);
    write(&mut nes, 0xF000, 0x0B);
    assert_eq!((read(&mut nes, 0x8000), read(&mut nes, 0xC000)), (3, 7));
}

#[test]
fn unsupported_headers_are_rejected() {
    let cart = |prg_len: usize, chr_kib: usize, submapper: u8| {
        Cartridge::from_bytes(&image(&vec![0; prg_len], chr_kib, submapper, false)).unwrap()
    };
    for (prg_len, submapper) in [(0x4000, 0), (0x40000, 0), (0x4000, 1), (0x20000, 1), (0x24000, 1), (0x40000, 1)] {
        assert!(Mapper::new(&cart(prg_len, 8, submapper)).is_ok(), "{} KiB, submapper {submapper}", prg_len >> 10);
    }
    for (prg_len, submapper, what) in [
        (0x80000, 0, "PRG-ROM"),
        (0x30000, 0, "PRG-ROM"),
        (0x14000, 1, "PRG-ROM"),
        (0x26000 - 0x2000 + 0x4000 * 2, 1, "option ROM"),
        (0x48000, 1, "option ROM"),
        (0x20000, 2, "submapper"),
    ] {
        let err = Mapper::new(&cart(prg_len, 8, submapper)).unwrap_err();
        assert!(err.to_string().contains(what), "{} KiB, submapper {submapper}: {err}", prg_len >> 10);
    }
    let err = Mapper::new(&cart(0x20000, 512, 0)).unwrap_err();
    assert!(err.to_string().contains("CHR"), "512 KiB of CHR: {err}");
}

#[test]
fn save_states_restore_the_registers() {
    let mut nes = after_burner();
    for (addr, value) in [(0x8000, 3), (0x9000, 4), (0xA000, 5), (0xB000, 6), (0xC000, 7), (0xD000, 8), (0xE000, 0x11)]
    {
        write(&mut nes, addr, value);
    }
    write(&mut nes, 0xF000, 0x02);
    let state = nes.save_state();
    let MapperSnapshot::Sunsoft4 { state: regs, chr_ram } = nes.bus.mapper.snapshot() else { panic!() };
    assert_eq!((regs.chr_banks, regs.nt_banks, regs.control, regs.prg, chr_ram), ([3, 4, 5, 6], [7, 8], 0x11, 2, None));
    write(&mut nes, 0xE000, 0x00);
    write(&mut nes, 0xF000, 0x05);
    write(&mut nes, 0x8000, 0x09);
    nes.load_state(&state).unwrap();
    assert_eq!((chr_windows(&nes)[0], nes.bus.peek(0x8000)), (6, 2));
    assert_eq!(ppu_peek(&nes, 0x2C00), 0x88, "CHR nametables, horizontal");
    assert_eq!(read(&mut nes, 0x8000), 2, "PRG mapping restored");
    nes.power_on();
    assert_eq!((chr_windows(&nes)[0], nes.bus.mapper.nametable(0)), (0, Nametable::Ciram(0)));
}

// ---------------------------------------------------------------------- rendering

/// A program that fills CIRAM with tiles, turns the background on, and in a loop of varying
/// length switches the nametables between CIRAM and CHR-ROM with every mirroring, the
/// nametable banks and the background's CHR banks, from tables at $FD00, so that the
/// switches land anywhere in the lines.
fn render_program() -> Vec<u8> {
    #[rustfmt::skip]
    let mut c = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A, // SEI CLD LDX #$FF TXS
        0xA9, 0x00, 0x8D, 0x00, 0x20, 0x8D, 0x01, 0x20, // rendering off
        0x2C, 0x02, 0x20, 0x10, 0xFB, 0x2C, 0x02, 0x20, 0x10, 0xFB, // two vblanks
        // Palettes: 32 bytes from $FC00.
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, 0xA2, 0x00,
        0xBD, 0x00, 0xFC, 0x8D, 0x07, 0x20, 0xE8, 0xE0, 0x20, 0xD0, 0xF5,
        // CIRAM: tile X at $2000+X..., 2 KiB.
        0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, 0xA0, 0x08,
        0x8E, 0x07, 0x20, 0xE8, 0xD0, 0xFA, 0x88, 0xD0, 0xF7,
        // Scroll 100, 0 from nametable $2000, background on.
        0xA9, 0x64, 0x8D, 0x05, 0x20, 0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x00, 0x20,
        0xA9, 0x0A, 0x8D, 0x01, 0x20,
    ];
    let main = 0xE000 + c.len() as u16;
    #[rustfmt::skip]
    c.extend([
        0xE8, 0x8A, 0x29, 0x1F, 0xA8, // INX TXA AND #$1F TAY
        0xB9, 0x00, 0xFD, 0x8D, 0x00, 0xE0, // LDA $FD00,Y STA $E000
        0xB9, 0x20, 0xFD, 0x8D, 0x00, 0xC0, // LDA $FD20,Y STA $C000
        0xB9, 0x40, 0xFD, 0x8D, 0x00, 0xD0, // LDA $FD40,Y STA $D000
        0xB9, 0x60, 0xFD, 0x8D, 0x00, 0x80, // LDA $FD60,Y STA $8000
        0xB9, 0x80, 0xFD, 0x8D, 0x00, 0x90, // LDA $FD80,Y STA $9000
        0xC8, // INY: wait 1-32 rounds
        0x88, 0xD0, 0xFD, // DEY BNE
    ]);
    let [lo, hi] = main.to_le_bytes();
    c.extend([0x4C, lo, hi]);

    let mut p = prg(8, &c);
    let fixed = &mut p[7 * 0x4000..];
    for i in 0..32usize {
        fixed[0x3C00 + i] = [0x0F, 0x16, 0x2A, 0x12][i % 4] + (i / 4) as u8;
        let i8 = i as u8;
        fixed[0x3D00 + i] = (i8 & 3) | (i8 >> 2 & 1) << 4;
        fixed[0x3D20 + i] = i8.wrapping_mul(5);
        fixed[0x3D40 + i] = i8.wrapping_mul(11) | 0x80;
        fixed[0x3D60 + i] = i8 >> 1;
        fixed[0x3D80 + i] = i8 >> 2 | 0x40;
    }
    p
}

#[test]
fn mid_frame_switches_render_like_dot_by_dot() {
    let cart = Cartridge::from_bytes(&image(&render_program(), 256, 0, false)).unwrap();
    let mut fast = Nes::new(&cart).unwrap();
    let mut dots = Nes::new(&cart).unwrap();
    dots.bus.ppu.fast_path = false;
    // Caught up at every dot: a write that switches what the PPU sees without catching it up
    // first would show here.
    let mut lockstep = Nes::new(&cart).unwrap();
    lockstep.bus.set_ppu_lockstep(true);
    let mut chr_lines = 0;
    for frame in 0..8 {
        fast.run_frame();
        dots.run_frame();
        lockstep.run_frame();
        fast.bus.sync_ppu();
        dots.bus.sync_ppu();
        assert!(fast.frame_buffer() == dots.frame_buffer(), "frame {frame}: pixels differ (dots)");
        assert!(fast.frame_buffer() == lockstep.frame_buffer(), "frame {frame}: pixels differ (lockstep)");
        assert!(fast.save_state() == dots.save_state(), "frame {frame}: state differs");
        chr_lines += usize::from(fast.bus.mapper.paged_view().is_some());
    }
    let colors: std::collections::HashSet<u16> = fast.frame_buffer().iter().map(|&p| p & 0x3F).collect();
    assert!(colors.len() >= 8, "a varied picture: {colors:?}");
    assert!(chr_lines > 0 && chr_lines < 8, "frames ending in either mode: {chr_lines}");
}
