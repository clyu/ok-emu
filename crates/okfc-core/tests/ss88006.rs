//! Mapper 18 (Jaleco SS88006): the register decoding (four bits per register, bank numbers in
//! pairs of registers), PRG banking, CHR banking, the mirroring, the PRG-RAM's enable and
//! write protection, header checks, the CPU-cycle IRQ counter (its exact timing, its four
//! widths, the count going on after the IRQ, the acknowledgements, and the lazy counting
//! against a counter clocked in every cycle), register writes while the PPU renders, in
//! batches like dot by dot, and save states, using synthetic cartridges.

use std::collections::HashMap;

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::ss88006::Ss88006;
use okfc_core::mapper::{Mapper, MapperSnapshot};

/// 8 KiB PRG-ROM banks of the test board (512 KiB, as many as the registers reach).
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

/// Like most of the games: no PRG-RAM, CHR-ROM.
const PLAIN: Header = Header { prg_ram: 0, battery: false, vertical: false, chr_ram: false };
/// 8 KiB of battery-backed PRG-RAM, like Jajamaru Gekimaden.
const BATTERY: Header = Header { prg_ram: 0x2000, battery: true, vertical: true, chr_ram: false };

/// NES 2.0 mapper 18 image: 8 KiB PRG banks starting with their bank number, 1 KiB CHR banks
/// with their number in the first byte and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { CHR_BANKS / 8 };
    let shift = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let (ram, nvram) = if h.battery { (0, shift(h.prg_ram)) } else { (shift(h.prg_ram), 0) };
    let flags6 = 0x20 | u8::from(h.battery) << 1 | u8::from(h.vertical);
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom as u8, flags6, 0x18];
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

fn board(nes: &Nes) -> &Ss88006 {
    match &nes.bus.mapper {
        Mapper::Ss88006(m) => m,
        _ => panic!("not an SS88006 board"),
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

/// Write bank number `bank` to the register pair at `addr` (low bits) and `addr + 1` (high
/// bits), as the games do.
fn write_pair(nes: &mut Nes, addr: u16, bank: u8) {
    write(nes, addr, bank & 0x0F);
    write(nes, addr + 1, bank >> 4);
}

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks_at_power_on() {
    let mut nes = console(PLAIN);
    assert_eq!(prg_windows(&nes), [0, 1, 2, 63]);
    let small = cart(PLAIN, &idle_prg(16));
    assert_eq!(prg_windows(&Nes::new(&small).unwrap()), [0, 1, 2, 15], "128 KiB, like the games");
    // So does the power button.
    write_pair(&mut nes, 0x8000, 9);
    write_pair(&mut nes, 0x8002, 10);
    write_pair(&mut nes, 0x9000, 11);
    assert_eq!(prg_windows(&nes), [9, 10, 11, 63]);
    nes.power_on();
    assert_eq!(prg_windows(&nes), [0, 1, 2, 63]);
}

#[test]
fn prg_banks_take_a_low_and_a_high_register() {
    let mut nes = console(PLAIN);
    write_pair(&mut nes, 0x8000, 0x25);
    write_pair(&mut nes, 0x8002, 0x3A);
    write_pair(&mut nes, 0x9000, 0x17);
    assert_eq!(prg_windows(&nes), [0x25, 0x3A, 0x17, 63]);
    assert_eq!(board(&nes).state().prg_banks, [0x25, 0x3A, 0x17]);
    // The low register takes bits 0-3 from its D3-D0, and leaves the high bits alone.
    write(&mut nes, 0x8000, 0xF6);
    assert_eq!(prg_windows(&nes)[0], 0x26);
    // The high register takes bits 4-5 from its D1-D0, and leaves the low bits alone.
    write(&mut nes, 0x8003, 0xFD);
    assert_eq!(prg_windows(&nes)[1], 0x1A);
    // Bank numbers wrap at the size of the image.
    let mut small = Nes::new(&cart(PLAIN, &idle_prg(16))).unwrap();
    write_pair(&mut small, 0x9000, 0x3E);
    write_pair(&mut small, 0x8000, 0x13);
    assert_eq!(prg_windows(&small), [3, 1, 14, 15]);
}

#[test]
fn registers_decode_a14_a12_and_a1_a0() {
    let mut nes = console(PLAIN);
    // A11-A2 are not connected: $8FFC is $8000, $87F1 $8001, $9AB6 $9002, ...
    write(&mut nes, 0x8FFC, 0x05);
    write(&mut nes, 0x87F1, 0x01);
    write(&mut nes, 0x803E, 0x06);
    write(&mut nes, 0x9FF8, 0x07);
    write(&mut nes, 0x9005, 0x02);
    assert_eq!(prg_windows(&nes), [0x15, 0x06, 0x27, 63]);
    write(&mut nes, 0xAFFE, 0x03);
    write(&mut nes, 0xD7F7, 0x0C);
    assert_eq!(chr_windows(&nes), [0, 3, 2, 3, 4, 5, 6, 0xC7]);
    write(&mut nes, 0xFFFE, 0x01);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    // $9003 is nothing.
    for addr in [0x9003, 0x9FFF] {
        write(&mut nes, addr, 0xFF);
    }
    assert_eq!(prg_windows(&nes), [0x15, 0x06, 0x27, 63]);
    assert_eq!(chr_windows(&nes), [0, 3, 2, 3, 4, 5, 6, 0xC7]);
    assert_eq!(board(&nes).state().prg_ram, 0);
}

#[test]
fn chr_banks_take_eight_bits_in_two_registers() {
    let mut nes = console(PLAIN);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 3, 4, 5, 6, 7], "power-on");
    let banks = [0x00, 0xFF, 0x80, 0x7F, 0x11, 0xA5, 0x5A, 0xC3];
    for (w, &b) in banks.iter().enumerate() {
        // $A000, $A002, $B000, $B002, ..., $D002.
        write_pair(&mut nes, 0xA000 + (w as u16 / 2) * 0x1000 + (w as u16 & 1) * 2, b);
    }
    assert_eq!(chr_windows(&nes), banks);
    assert_eq!(board(&nes).state().chr_banks, banks);
    // Each register takes D3-D0, and leaves the other half alone.
    write(&mut nes, 0xA000, 0x7E);
    write(&mut nes, 0xA003, 0x92);
    assert_eq!(chr_windows(&nes)[..2], [0x0E, 0x2F]);
    assert_eq!(prg_windows(&nes), [0, 1, 2, 63]);
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = console(Header { chr_ram: true, ..PLAIN });
    for w in 0..8u16 {
        write_pair(&mut nes, 0xA000 + (w / 2) * 0x1000 + (w & 1) * 2, 7 - w as u8);
    }
    // 8 KiB: the bank numbers wrap at 8.
    write_pair(&mut nes, 0xD002, 0xF8);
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
    // Bits 0-1; the others do nothing.
    let expected = [
        (0x00, Mirroring::Horizontal),
        (0x01, Mirroring::Vertical),
        (0x02, Mirroring::SingleScreenLow),
        (0x03, Mirroring::SingleScreenHigh),
        (0xFC, Mirroring::Horizontal),
        (0x0D, Mirroring::Vertical),
    ];
    for (v, m) in expected {
        write(&mut nes, 0xF002, v);
        assert_eq!(nes.bus.mapper.mirroring(), m, "{v:02X}");
    }
    // Writes to $2000 land in CIRAM where the mirroring says.
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2805), 0x77, "vertical");
    write(&mut nes, 0xF002, 0x02);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2C05), 0x77, "one screen, page 0");
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2406, 0x55);
    write(&mut nes, 0xF002, 0x03);
    assert_ne!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2006), 0x55, "one screen, page 1");
    write(&mut nes, 0xF002, 0x00);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2406), 0x55, "horizontal");
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2006), 0x55, "horizontal");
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
fn prg_ram_enable_and_write_protection() {
    let mut nes = console(BATTERY);
    // Disabled at power-on: open bus, and writes go nowhere.
    write(&mut nes, 0x6000, 0x5A);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x61), 0x61);
    assert_eq!(nes.battery_ram()[0], 0);
    // Bit 0 enables it, bit 1 its writes.
    write(&mut nes, 0x9002, 0x03);
    write(&mut nes, 0x6000, 0x5A);
    write(&mut nes, 0x7FFF, 0xA5);
    assert_eq!([nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)], [0x5A, 0xA5]);
    assert_eq!(nes.battery_ram()[0x1FFF], 0xA5);
    // Enabled without bit 1, it reads but ignores writes.
    write(&mut nes, 0x9002, 0x01);
    write(&mut nes, 0x6000, 0x11);
    assert_eq!(nes.bus.read_access(0x6000), 0x5A);
    // Bit 1 alone does not enable it; the other bits do nothing ($9006 is $9002).
    write(&mut nes, 0x9006, 0xFE);
    write(&mut nes, 0x6000, 0x22);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x62), 0x62);
    write(&mut nes, 0x9002, 0xFF);
    assert_eq!(nes.bus.read_access(0x6000), 0x5A);
    assert_eq!(board(&nes).state().prg_ram, 0x03);
    // A write to the protected RAM reaches no register.
    assert_eq!(prg_windows(&nes), [0, 1, 2, 63]);
    // The power button disables it again.
    nes.power_on();
    assert_eq!(read_with_bus(&mut nes, 0x7FFF, 0x63), 0x63);
    write(&mut nes, 0x9002, 0x01);
    assert_eq!(nes.bus.read_access(0x7FFF), 0xA5);
}

#[test]
fn missing_ram_is_open_bus() {
    let mut nes = console(PLAIN);
    write(&mut nes, 0x9002, 0x03);
    write(&mut nes, 0x6000, 0x3C);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x61), 0x61);
    assert_eq!(prg_windows(&nes), [0, 1, 2, 63], "the write reached no register");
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
    for i in 0..4 {
        write(nes, 0xE000 + i, (value >> (4 * i)) as u8 & 0x0F);
    }
}

/// Load `value` into the stopped counter and start it with $F001 = `control`, as the games
/// do.
fn start(nes: &mut Nes, value: u16, control: u8) {
    write(nes, 0xF001, 0);
    set_reload(nes, value);
    write(nes, 0xF000, 0);
    write(nes, 0xF001, control);
}

#[test]
fn counter_raises_the_irq_when_it_borrows() {
    for value in [0u16, 1, 2, 3, 0x100, 0x1234, 0xFFFF] {
        let mut nes = console(PLAIN);
        // The write cycle's clock comes before the enable; the next one sees the counter at
        // `value`, the `value`th decrements it to 0 and the one after borrows. The CPU sees
        // the IRQ at the end of that cycle.
        start(&mut nes, value, 0x01);
        assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(u64::from(value) + 2), "counter {value:04X}");
        assert_eq!(counter(&nes), 0xFFFF, "counter {value:04X}");
        // The IRQ stays asserted, and the count goes on.
        run_cycles(&mut nes, 1000);
        assert_eq!(counter(&nes), 0xFFFF - 1000, "counter {value:04X}");
        assert!(nes.bus.mapper.irq_line());
        assert_eq!(nes.bus.mapper.cpu_irq_cycle(), None);
    }
}

#[test]
fn counter_goes_on_after_the_irq() {
    let mut nes = console(PLAIN);
    start(&mut nes, 10, 0x01);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(12));
    // Acknowledged without a reload, it raises the IRQ again after all 2^16 values: the
    // write's cycle counted.
    write(&mut nes, 0xF001, 0x01);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(counter(&nes), 0xFFFE);
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(0x10000));
    // In the 8-bit width, every 256 cycles.
    for _ in 0..4 {
        write(&mut nes, 0xF001, 0x05);
        assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(0x100));
    }
}

#[test]
fn widths_keep_the_bits_above() {
    // Bit 3 overrides bit 2, which overrides bit 1; none gives 16 bits.
    let widths = [(0x01, 0xFFFF), (0x03, 0x0FFF), (0x05, 0x00FF), (0x07, 0x00FF), (0x09, 0x000F), (0x0F, 0x000F)];
    for (control, mask) in widths {
        let mut nes = console(PLAIN);
        assert_eq!(board(&nes).state().irq_mask(), 0xFFFF, "power-on");
        // The reload copies all 16 bits, whatever the width.
        start(&mut nes, 0x1232, control);
        assert_eq!(counter(&nes), 0x1232);
        assert_eq!(board(&nes).state().irq_mask(), mask, "{control:02X}");
        let low = u64::from(0x1232 & mask);
        assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(low + 2), "{control:02X}");
        // The borrow does not reach the bits above.
        assert_eq!(counter(&nes), 0x1232 | mask, "{control:02X}");
        write(&mut nes, 0xF001, control);
        assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(u64::from(mask) + 1), "{control:02X}");
        assert_eq!(counter(&nes), 0x1232 | mask, "{control:02X}");
    }
}

#[test]
fn width_change_while_counting() {
    // The wiki's example: $1232 in the 4-bit width counts $1231, $1230, $123F (IRQ).
    let mut nes = console(PLAIN);
    start(&mut nes, 0x1232, 0x09);
    run_cycles(&mut nes, 3);
    assert_eq!(counter(&nes), 0x1230);
    assert!(!nes.bus.mapper.irq_line());
    run_cycles(&mut nes, 1);
    assert_eq!(counter(&nes), 0x123F);
    assert!(nes.bus.mapper.irq_line());
    // Widened to 16 bits, the counter goes on from its value; its write cycle counted in the
    // old width.
    write(&mut nes, 0xF001, 0x01);
    assert_eq!(counter(&nes), 0x123E);
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(0x123E + 2));
}

#[test]
fn irq_stays_asserted_until_f000_or_f001_is_written() {
    let mut nes = console(PLAIN);
    start(&mut nes, 0x10, 0x01);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(0x12));
    // Neither the reload value nor any other register acknowledges it.
    set_reload(&mut nes, 0x20);
    for addr in [0x8000, 0x9000, 0x9002, 0x9003, 0xA000, 0xD003, 0xF002, 0xF003] {
        write(&mut nes, addr, 0);
    }
    assert!(nes.bus.mapper.irq_line());
    // $F001 does, even when it stops the counter.
    write(&mut nes, 0xF001, 0x00);
    assert!(!nes.bus.mapper.irq_line());
    let held = counter(&nes);
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), None);
    assert_eq!(counter(&nes), held);
    // $F000 copies the reload value in, and acknowledges.
    write(&mut nes, 0xF001, 0x01);
    assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(u64::from(held) + 2));
    write(&mut nes, 0xF000, 0);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(counter(&nes), 0x20);
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x21 + 1));
    // $FFFC is $F000.
    set_reload(&mut nes, 0x30);
    write(&mut nes, 0xFFFC, 0);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(cycles_until_irq(&mut nes, 1000), Some(0x31 + 1));
}

#[test]
fn reload_value_leaves_the_running_counter_alone() {
    let mut nes = console(PLAIN);
    start(&mut nes, 1000, 0x01);
    run_cycles(&mut nes, 101);
    assert_eq!(counter(&nes), 900);
    set_reload(&mut nes, 0x10);
    // The writes' cycle counted.
    assert_eq!(counter(&nes), 899);
    assert_eq!(board(&nes).state().irq_reload, 0x10);
    assert_eq!(cycles_until_irq(&mut nes, 2000), Some(899 + 2));
}

#[test]
fn counter_holds_while_disabled() {
    let mut nes = console(PLAIN);
    // Loaded while disabled, it does not count.
    set_reload(&mut nes, 500);
    write(&mut nes, 0xF000, 0);
    assert_eq!(cycles_until_irq(&mut nes, 2000), None);
    assert_eq!(counter(&nes), 500);
    write(&mut nes, 0xF001, 0x01);
    run_cycles(&mut nes, 11);
    // Disabled again: the write cycle counted.
    write(&mut nes, 0xF001, 0xF0);
    assert_eq!(counter(&nes), 489);
    assert_eq!(cycles_until_irq(&mut nes, 2000), None);
    assert_eq!(counter(&nes), 489);
    // Enabled again, it goes on from there.
    write(&mut nes, 0xF001, 0xF1);
    assert_eq!(cycles_until_irq(&mut nes, 2000), Some(489 + 2));
}

#[test]
fn reload_while_counting_restarts_the_count() {
    let mut nes = console(PLAIN);
    start(&mut nes, 1000, 0x01);
    run_cycles(&mut nes, 300);
    set_reload(&mut nes, 50);
    write(&mut nes, 0xF000, 0);
    assert_eq!(counter(&nes), 50);
    assert_eq!(cycles_until_irq(&mut nes, 2000), Some(50 + 2));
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
const STA_ZP: u8 = 0x85;
const ORA_ZP: u8 = 0x05;
const BIT_ABS: u8 = 0x2C;
const AND_IMM: u8 = 0x29;
const LSR: u8 = 0x4A;
const INC_ZP: u8 = 0xE6;
const BPL: u8 = 0x10;
const BNE: u8 = 0xD0;
const BEQ: u8 = 0xF0;
const JMP: u8 = 0x4C;

/// What the IRQ program does besides counting IRQs.
mod flag {
    /// The IRQ handler writes a short reload value and copies it into the counter at $F000
    /// (several IRQs per frame); otherwise it acknowledges at $F001 with the same control
    /// value, and the counter goes on through all its values.
    pub const REARM: u8 = 0x01;
    /// The IRQ handler switches the background's first CHR bank (both halves) and the
    /// mirroring (the picture depends on the IRQ timing).
    pub const CHR: u8 = 0x04;
    /// The main loop switches the PRG banks at $8000 and $C000 and the PRG-RAM's enable and
    /// protection, and reads both windows and PRG-RAM.
    pub const PRG: u8 = 0x08;
    /// The main loop turns the counter on and off while it runs (which also acknowledges).
    pub const TOGGLE: u8 = 0x10;
}

/// A program that renders, starts the IRQ counter at `start` with $F001 = `control` in every
/// NMI and counts IRQs at $12 (frames at $11).
fn irq_program(h: Header, start: u16, reload: u8, control: u8, flags: u8) -> Cartridge {
    const CFG: u16 = 0xFFF0; // start nibbles 0-3, reload, flags, control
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
    // Different tiles in the two CIRAM pages (vertical mirroring), so that the one-screen
    // modes show.
    a.op(&[LDA_IMM, 1]).abs(STA_ABS, 0xF002);
    a.op(&[LDA_IMM, 0x20]).abs(STA_ABS, 0x2006).op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2006);
    a.op(&[0xA0, 0x08, 0xA2, 0x00]); // LDY #8 LDX #0: 8 x 256 bytes
    a.label("nt").op(&[0x8A, 0xC0, 0x05, 0x6A]).abs(STA_ABS, 0x2007); // TXA CPY #5 ROR A
    a.op(&[0xE8]).branch(BNE, "nt").op(&[0x88]).branch(BNE, "nt"); // INX, DEY
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000); // NMI on, sprites at $1000
    a.op(&[LDA_IMM, 0x1E]).abs(STA_ABS, 0x2001);
    a.op(&[0x58]); // CLI
    a.label("main").op(&[INC_ZP, 0x10]);
    a.abs(LDA_ABS, CFG + 5).op(&[AND_IMM, flag::PRG]).branch(BEQ, "no_prg");
    // The loop count picks the banks (bits 0-2 and 4-5) and the PRG-RAM access (bits 2-3).
    a.op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0x8000).abs(STA_ABS, 0x9000);
    a.op(&[LSR, LSR]).abs(STA_ABS, 0x9002).op(&[LSR, LSR]).abs(STA_ABS, 0x8001);
    a.abs(LDA_ABS, 0x8000).abs(STA_ABS, 0x0300).abs(LDA_ABS, 0xC000).abs(STA_ABS, 0x0301);
    a.abs(LDA_ABS, 0x6123).abs(STA_ABS, 0x0302).op(&[LDA_ZP, 0x10]).abs(STA_ABS, 0x6123);
    a.label("no_prg").abs(LDA_ABS, CFG + 5).op(&[AND_IMM, flag::TOGGLE]).branch(BEQ, "main");
    // The width from the configuration, the enable from bit 0 of the loop count.
    a.abs(LDA_ABS, CFG + 6).op(&[AND_IMM, 0x0E, STA_ZP, 0x13]);
    a.op(&[LDA_ZP, 0x10, AND_IMM, 1, ORA_ZP, 0x13]).abs(STA_ABS, 0xF001);
    a.jump("main");

    a.label("nmi").op(&[0x48, INC_ZP, 0x11]); // PHA INC $11
    a.op(&[LDA_IMM, 0x02]).abs(STA_ABS, 0x4014);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0x2005).abs(STA_ABS, 0x2005);
    a.op(&[LDA_IMM, 0x88]).abs(STA_ABS, 0x2000);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0xF001); // stop
    a.abs(STA_ABS, 0xA000).abs(STA_ABS, 0xA001); // CHR bank 0
    a.op(&[LDA_IMM, 1]).abs(STA_ABS, 0xF002); // vertical
    for i in 0..4 {
        a.abs(LDA_ABS, CFG + i).abs(STA_ABS, 0xE000 + i);
    }
    a.abs(STA_ABS, 0xF000).abs(LDA_ABS, CFG + 6).abs(STA_ABS, 0xF001); // load, start
    a.op(&[0x68, 0x40]); // PLA RTI

    a.label("irq").op(&[0x48, INC_ZP, 0x12]);
    a.abs(LDA_ABS, CFG + 5).op(&[AND_IMM, flag::REARM]).branch(BEQ, "ack");
    a.abs(LDA_ABS, CFG + 4).abs(STA_ABS, 0xE000).op(&[LSR, LSR, LSR, LSR]).abs(STA_ABS, 0xE001);
    a.op(&[LDA_IMM, 0]).abs(STA_ABS, 0xE002).abs(STA_ABS, 0xE003);
    a.abs(STA_ABS, 0xF000).jump("irq_chr");
    a.label("ack").abs(LDA_ABS, CFG + 6).abs(STA_ABS, 0xF001);
    a.label("irq_chr").abs(LDA_ABS, CFG + 5).op(&[AND_IMM, flag::CHR]).branch(BEQ, "done");
    a.op(&[LDA_ZP, 0x12]).abs(STA_ABS, 0xA000).abs(STA_ABS, 0xF002).op(&[LSR, LSR]).abs(STA_ABS, 0xA001);
    a.label("done").op(&[0x68, 0x40]); // PLA RTI
    let (code, labels) = a.finish();

    let mut prg = idle_prg(PRG_BANKS);
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    for i in 0..64usize {
        let s = [(i * 7 % 232) as u8, (i * 3) as u8, (i & 3) as u8, (i * 13) as u8];
        prg[last + 0x1E00 + i * 4..][..4].copy_from_slice(&s);
    }
    let nibbles = [0, 4, 8, 12].map(|shift| (start >> shift) as u8 & 0x0F);
    prg[last + 0x1FF0..][..4].copy_from_slice(&nibbles);
    prg[last + 0x1FF4..][..3].copy_from_slice(&[reload, flags, control]);
    let vectors = [labels["nmi"], labels["reset"], labels["irq"]];
    for (i, v) in vectors.iter().enumerate() {
        prg[last + 0x1FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
    }
    cart(h, &prg)
}

/// The board state with the counter as of now: the cycle up to which it was last clocked
/// depends on how often it was brought up to date, which the program cannot see.
fn board_view(nes: &Nes) -> String {
    let MapperSnapshot::Ss88006 { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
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
    let variants: &[(&str, Header, u16, u8, u8, u8)] = &[
        ("one IRQ per frame", PLAIN, 6000, 0, 0x01, CHR | PRG),
        ("re-armed", BATTERY, 2000, 150, 0x01, REARM | CHR | PRG),
        ("IRQ storm", PLAIN, 1, 1, 0x01, REARM | CHR),
        ("4-bit", PLAIN, 0x5A35, 0, 0x09, CHR),
        ("8-bit", BATTERY, 0x1234, 0, 0x05, CHR | PRG),
        ("12-bit re-armed", PLAIN, 0x0FFF, 200, 0x03, REARM | CHR),
        ("stopped", PLAIN, 100, 0, 0x00, CHR | PRG),
        ("toggled", PLAIN, 3000, 255, 0x01, REARM | CHR | TOGGLE),
        ("toggled, 8-bit", BATTERY, 700, 0, 0x05, CHR | PRG | TOGGLE),
    ];
    for &(what, h, start, reload, control, flags) in variants {
        let irqs = compare_with_lockstep(&irq_program(h, start, reload, control, flags), 8, what);
        assert_eq!(irqs == 0, control == 0, "{what}: {irqs} IRQs");
    }
}

#[test]
fn irq_program_takes_one_irq_per_frame() {
    let cart = irq_program(PLAIN, 6000, 0, 0x01, flag::CHR);
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..10 {
        nes.run_frame();
    }
    let (frames, irqs) = (nes.bus.peek(0x11), nes.bus.peek(0x12));
    assert!(frames >= 6 && irqs.abs_diff(frames) <= 1, "frames {frames}, IRQs {irqs}");
}

#[test]
fn save_state_keeps_the_running_counter() {
    let cart = irq_program(BATTERY, 2500, 120, 0x01, flag::REARM | flag::CHR | flag::PRG);
    let mut nes = Nes::new(&cart).unwrap();
    // The program takes some 3 frames to start the counter.
    for _ in 0..5 {
        nes.run_frame();
    }
    // In the middle of a frame, with the counter running.
    for _ in 0..3000 {
        nes.step();
    }
    assert_eq!(board(&nes).state().irq_control, 0x01);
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
    let mut nes = console(BATTERY);
    write_pair(&mut nes, 0x8000, 0x25);
    write_pair(&mut nes, 0x9000, 0x16);
    write_pair(&mut nes, 0xB002, 0x33);
    write(&mut nes, 0xF002, 0x03);
    write(&mut nes, 0x9002, 0x03);
    write(&mut nes, 0x6000, 0x99);
    let state = nes.save_state();
    write_pair(&mut nes, 0x8000, 0x01);
    write_pair(&mut nes, 0x9000, 0x02);
    write_pair(&mut nes, 0xB002, 0x00);
    write(&mut nes, 0xF002, 0x00);
    write(&mut nes, 0x9002, 0x00);
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [0x25, 1, 0x16, 63]);
    assert_eq!(chr_windows(&nes), [0, 1, 2, 0x33, 4, 5, 6, 7]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh);
    assert_eq!(nes.bus.read_access(0x6000), 0x99, "the PRG-RAM enabled again");
}

// ---------------------------------------------------------------------- rendering

fn poke(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
}

/// A program that keeps rewriting the CHR banks (both halves), the mirroring, the PRG banks,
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
        0x8D, 0x00, 0xA0, 0x49, 0x05, // STA $A000 EOR #$05
        0x8D, 0x03, 0xC0, 0x49, 0x0B, // STA $C003 EOR #$0B
        0x8D, 0x01, 0xB0, 0x49, 0x16, // STA $B001 EOR #$16
        0x8D, 0x02, 0xD0, 0x4A, // STA $D002 LSR A
        0x8D, 0x02, 0xF0, 0x8A, // STA $F002 TXA
        0x8D, 0x00, 0x80, 0x0A, // STA $8000 ASL A
        0x8D, 0x01, 0x90, 0x8A, // STA $9001 TXA
        0x8D, 0x02, 0x80, // STA $8002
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
