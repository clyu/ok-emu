//! Mapper 105 (NES-EVENT): the PRG lock until $A000 bit 4 goes from 0 to 1 (and again after
//! reset), the two PRG-ROM chips (the first in 32 KiB banks with the MMC1's PRG A14, the second
//! banked by the MMC1), the unbanked CHR-RAM, the mirroring, PRG-RAM, header checks, the timer
//! (when it runs, its IRQ at the DIP switch count, the acknowledgement, the lazy counting
//! against a counter clocked in every cycle), register writes while the PPU renders, in batches
//! like dot by dot, and save states, using synthetic cartridges. The timer takes over six
//! minutes to reach its IRQ: the tests move its counter close to it in a save state.

use okfc_core::Nes;
use okfc_core::arena::{Access, Region};
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::nes_event::{IRQ_COUNT, NesEvent, NesEventState};
use okfc_core::mapper::{Mapper, MapperError, MapperSnapshot};

/// 16 KiB PRG-ROM banks of the board: two 128 KiB chips.
const PRG_BANKS: usize = 16;
/// Address of the idle loop in every PRG bank.
const IDLE: u16 = 0xFFF0;

/// NES 2.0 mapper 105 image with 8 KiB of CHR-RAM, like the game's, and `prg_ram` bytes of
/// PRG-RAM. Every 16 KiB PRG bank starts with its number, holds `program` at its offset $2000
/// ($E000 when the bank is at $C000), and ends with an idle loop and the `vectors` NMI, reset
/// and IRQ (so any bank can sit at $C000).
fn image(prg_ram: usize, program: &[u8], vectors: [u16; 3]) -> Vec<u8> {
    let nibble = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, PRG_BANKS as u8, 0, 0x90, 0x68];
    img.extend_from_slice(&[0, 0, nibble(prg_ram), 0x07, 0, 0, 0, 0]);
    for b in 0..PRG_BANKS {
        let mut bank = vec![0xEA; 0x4000];
        bank[0] = b as u8;
        bank[0x2000..0x2000 + program.len()].copy_from_slice(program);
        // $FFF0: JMP $FFF0; $FFF3: RTI.
        bank[0x3FF0..0x3FF4].copy_from_slice(&[0x4C, 0xF0, 0xFF, 0x40]);
        for (i, v) in vectors.iter().enumerate() {
            bank[0x3FFA + 2 * i..][..2].copy_from_slice(&v.to_le_bytes());
        }
        img.extend(bank);
    }
    img
}

fn cart_with(prg_ram: usize) -> Cartridge {
    Cartridge::from_bytes(&image(prg_ram, &[], [IDLE + 3, IDLE, IDLE + 3])).unwrap()
}

/// Like the game's board: 8 KiB of PRG-RAM.
fn console() -> Nes {
    Nes::new(&cart_with(0x2000)).unwrap()
}

/// Load a register through the serial port: five writes, LSB first.
fn load(nes: &mut Nes, addr: u16, value: u8) {
    for i in 0..5 {
        nes.bus.write_access(addr, (value >> i) & 1);
    }
}

/// Unlock as the game does: $A000 = 0, then $10 (and leave the timer held).
fn unlock(nes: &mut Nes) {
    load(nes, 0xA000, 0x00);
    load(nes, 0xA000, 0x10);
    assert!(board(nes).state().unlocked);
}

fn board(nes: &Nes) -> &NesEvent {
    match &nes.bus.mapper {
        Mapper::NesEvent(m) => m,
        m => panic!("not a NES-EVENT board: {}", m.name()),
    }
}

/// PRG banks shown at $8000 and $C000.
fn prg_windows(nes: &Nes) -> [u8; 2] {
    [nes.bus.peek(0x8000), nes.bus.peek(0xC000)]
}

// ---------------------------------------------------------------------- banking

#[test]
fn power_on_shows_the_first_32k_until_unlocked() {
    let mut nes = console();
    assert_eq!(prg_windows(&nes), [0, 1]);
    assert!(!board(&nes).state().unlocked);
    assert_eq!(board(&nes).state().mmc1.chr[0], 0x10, "$A000 starts with the timer held");
    // The chip select and the bank bits do nothing while locked, with bit 4 set throughout.
    for a000 in [0x18, 0x1E, 0x16] {
        load(&mut nes, 0xA000, a000);
        assert_eq!(prg_windows(&nes), [0, 1], "$A000 = {a000:02X}");
    }
    // The MMC1's PRG A14 still reaches the chip: PRG mode 3 shows $E000 bit 0's half at
    // $8000, and the upper half at $C000; mode 2 the lower half at $8000.
    load(&mut nes, 0xE000, 0x01);
    assert_eq!(prg_windows(&nes), [1, 1]);
    load(&mut nes, 0x8000, 0x08);
    assert_eq!(prg_windows(&nes), [0, 1]);
    load(&mut nes, 0xE000, 0x00);
    assert_eq!(prg_windows(&nes), [0, 0]);
    load(&mut nes, 0x8000, 0x0C);
    // Bit 4 cleared: still locked, and now the counter runs; set again: unlocked, which
    // shows the 32 KiB bank of the second chip that the register selects.
    load(&mut nes, 0xA000, 0x08);
    assert_eq!(prg_windows(&nes), [0, 1]);
    assert!(!board(&nes).state().unlocked);
    load(&mut nes, 0xA000, 0x18);
    assert!(board(&nes).state().unlocked);
    assert_eq!(prg_windows(&nes), [8, 15]);
    // It stays unlocked whatever bit 4 does.
    load(&mut nes, 0xA000, 0x02);
    assert_eq!(prg_windows(&nes), [2, 3]);
}

#[test]
fn first_chip_has_32k_banks_with_the_mmc1s_a14() {
    let mut nes = console();
    unlock(&mut nes);
    for bank in 0..4u8 {
        let a000 = bank << 1 | 0x10;
        load(&mut nes, 0xA000, a000);
        let (lo, hi) = (bank * 2, bank * 2 + 1);
        // Control $0C (power-on): mode 3, $E000 bit 0 at $8000, the upper half at $C000.
        load(&mut nes, 0x8000, 0x0C);
        load(&mut nes, 0xE000, 0x0E);
        assert_eq!(prg_windows(&nes), [lo, hi], "bank {bank}, mode 3");
        load(&mut nes, 0xE000, 0x0F);
        assert_eq!(prg_windows(&nes), [hi, hi], "bank {bank}, mode 3, odd");
        // Mode 2: the lower half at $8000.
        load(&mut nes, 0x8000, 0x08);
        assert_eq!(prg_windows(&nes), [lo, hi], "bank {bank}, mode 2, odd");
        load(&mut nes, 0xE000, 0x00);
        assert_eq!(prg_windows(&nes), [lo, lo], "bank {bank}, mode 2, even");
        // Mode 0: 32 KiB, $E000 ignored.
        load(&mut nes, 0x8000, 0x00);
        load(&mut nes, 0xE000, 0x07);
        assert_eq!(prg_windows(&nes), [lo, hi], "bank {bank}, mode 0");
        // Bit 0 selects nothing.
        load(&mut nes, 0xA000, a000 | 1);
        assert_eq!(prg_windows(&nes), [lo, hi], "bank {bank}, bit 0");
    }
}

#[test]
fn second_chip_is_banked_by_the_mmc1() {
    let mut nes = console();
    unlock(&mut nes);
    // Bits 1-2 select nothing in the second chip.
    for a000 in [0x18, 0x1E, 0x08] {
        load(&mut nes, 0xA000, a000);
        for e000 in 0..16u8 {
            load(&mut nes, 0xE000, e000);
            let b = 8 | (e000 & 7);
            load(&mut nes, 0x8000, 0x0C);
            assert_eq!(prg_windows(&nes), [b, 15], "mode 3, $E000 = {e000:02X}");
            load(&mut nes, 0x8000, 0x08);
            assert_eq!(prg_windows(&nes), [8, b], "mode 2, $E000 = {e000:02X}");
            load(&mut nes, 0x8000, 0x04);
            assert_eq!(prg_windows(&nes), [b & !1, b | 1], "mode 1, $E000 = {e000:02X}");
        }
    }
}

#[test]
fn reset_locks_again() {
    let mut nes = console();
    unlock(&mut nes);
    load(&mut nes, 0x8000, 0x0E);
    load(&mut nes, 0xE000, 0x03);
    load(&mut nes, 0xA000, 0x08);
    assert_eq!(prg_windows(&nes), [11, 15]);
    nes.reset();
    // The MMC1 keeps its registers: the first chip's bank 0, halves as the MMC1 says.
    assert!(!board(&nes).state().unlocked);
    assert_eq!(board(&nes).state().mmc1.chr[0], 0x08);
    assert_eq!(prg_windows(&nes), [1, 1]);
    // $A000 bit 4 was clear: setting it unlocks.
    load(&mut nes, 0xA000, 0x18);
    assert_eq!(prg_windows(&nes), [11, 15]);
    // With bit 4 set at the reset, it has to be cleared first.
    nes.reset();
    load(&mut nes, 0xA000, 0x12);
    assert_eq!(prg_windows(&nes), [1, 1]);
    load(&mut nes, 0xA000, 0x02);
    assert_eq!(prg_windows(&nes), [1, 1]);
    load(&mut nes, 0xA000, 0x12);
    assert_eq!(prg_windows(&nes), [3, 3]);
}

#[test]
fn power_on_resets_the_board() {
    let mut nes = console();
    unlock(&mut nes);
    load(&mut nes, 0x8000, 0x03);
    load(&mut nes, 0xE000, 0x15);
    load(&mut nes, 0xA000, 0x08);
    nes.bus.write_access(0x8000, 1);
    nes.power_on();
    let s = board(&nes).state();
    assert_eq!((s.mmc1.control, s.mmc1.chr[0], s.mmc1.prg, s.mmc1.shift_count), (0x0C, 0x10, 0, 0));
    assert!(!s.unlocked && s.counter == 0 && !s.irq_pending);
    assert_eq!(prg_windows(&nes), [0, 1]);
    assert_eq!(nes.bus.arena.access(0x6000), Access::ReadWrite);
    assert_eq!(nes.bus.mapper.cpu_irq_cycle(), None);
}

#[test]
fn chr_ram_is_not_banked() {
    let mut nes = console();
    unlock(&mut nes);
    for (addr, value) in [(0x0000, 0x11), (0x0FFF, 0x22), (0x1000, 0x33), (0x1FFF, 0x44)] {
        nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
    }
    let pattern = |nes: &Nes| [0x0000, 0x0FFF, 0x1000, 0x1FFF].map(|a| nes.bus.ppu.peek_vram(&nes.bus.mapper, a));
    assert_eq!(pattern(&nes), [0x11, 0x22, 0x33, 0x44]);
    // 4 KiB CHR mode, odd and even banks in both registers: the same 8 KiB.
    for (control, a000, c000) in [(0x1C, 0x11, 0x00), (0x1C, 0x10, 0x01), (0x0C, 0x13, 0x1F)] {
        load(&mut nes, 0x8000, control);
        load(&mut nes, 0xA000, a000);
        load(&mut nes, 0xC000, c000);
        assert_eq!(pattern(&nes), [0x11, 0x22, 0x33, 0x44], "{control:02X} {a000:02X} {c000:02X}");
        assert_eq!(nes.bus.mapper.chr_view().read(0x1FFF), 0x44);
    }
    assert_eq!(nes.bus.mapper.chr_len(), 0x2000);
}

#[test]
fn mirroring() {
    let mut nes = console();
    for (control, mirroring) in [
        (0x0C, Mirroring::SingleScreenLow),
        (0x0D, Mirroring::SingleScreenHigh),
        (0x0E, Mirroring::Vertical),
        (0x0F, Mirroring::Horizontal),
    ] {
        load(&mut nes, 0x8000, control);
        assert_eq!(nes.bus.mapper.mirroring(), mirroring);
    }
}

#[test]
fn prg_ram_disable() {
    let mut nes = console();
    nes.bus.write_access(0x6123, 0x5A);
    assert_eq!(nes.bus.read_access(0x6123), 0x5A);
    load(&mut nes, 0xE000, 0x10);
    assert_eq!(nes.bus.arena.access(0x6000), Access::None);
    nes.bus.open_bus = 0x77;
    assert_eq!(nes.bus.read_access(0x6123), 0x77, "disabled RAM is open bus");
    nes.bus.write_access(0x6123, 0xA5);
    load(&mut nes, 0xE000, 0x00);
    assert_eq!(nes.bus.read_access(0x6123), 0x5A, "writes to disabled RAM are lost");
    // Without PRG-RAM in the header, $6000-$7FFF is open bus.
    let mut none = Nes::new(&cart_with(0)).unwrap();
    none.bus.open_bus = 0x66;
    assert_eq!(none.bus.read_access(0x6000), 0x66);
}

#[test]
fn unsupported_headers_are_rejected() {
    let good = image(0x2000, &[], [IDLE; 3]);
    assert!(Cartridge::from_bytes(&good).is_ok_and(|c| Mapper::new(&c).is_ok()));
    let mut submapper = good.clone();
    submapper[8] = 0x10;
    let mut small = good[..16 + 0x20000].to_vec();
    small[4] = 8;
    let mut chr_rom = good.clone();
    chr_rom[5] = 2;
    chr_rom[11] = 0;
    chr_rom.extend(vec![0; 0x4000]);
    let mut big_ram = good.clone();
    big_ram[10] = 0x08;
    for (what, img) in [("submapper", submapper), ("128 KiB", small), ("16 KiB CHR", chr_rom), ("16 KiB RAM", big_ram)]
    {
        let cart = Cartridge::from_bytes(&img).unwrap();
        assert!(matches!(Mapper::new(&cart), Err(MapperError::Invalid(_))), "{what}");
    }
}

// ---------------------------------------------------------------------- timer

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

fn counter(nes: &Nes) -> u32 {
    board(nes).counter_at(nes.cycles())
}

/// Move the counter to `value` (below the IRQ) as of the start of the current cycle, as a
/// save state could, and have the console schedule its IRQ again.
fn set_counter(nes: &mut Nes, value: u32) {
    let MapperSnapshot::NesEvent { mut state, chr_ram } = nes.bus.mapper.snapshot() else { panic!() };
    state.counter = value;
    state.irq_pending = false;
    state.irq_synced = nes.cycles();
    nes.bus.mapper.restore(&MapperSnapshot::NesEvent { state, chr_ram }).unwrap();
    // It schedules the board's IRQ again; consoles that run in lockstep turn it on again.
    nes.bus.set_ppu_lockstep(false);
}

#[test]
fn the_timer_runs_while_bit_4_is_clear() {
    let mut nes = console();
    run_cycles(&mut nes, 1000);
    assert_eq!(counter(&nes), 0, "held at power-on");
    assert_eq!(nes.bus.mapper.cpu_irq_cycle(), None);
    // Cleared, it counts from the next cycle on, locked or not.
    let start = nes.cycles();
    load(&mut nes, 0xA000, 0x00);
    assert_eq!(nes.bus.mapper.cpu_irq_cycle(), Some(start + 1 + u64::from(IRQ_COUNT)));
    run_cycles(&mut nes, 1001);
    assert_eq!(counter(&nes), 1000);
    // Bank switches leave it running.
    load(&mut nes, 0xA000, 0x0E);
    load(&mut nes, 0x8000, 0x02);
    run_cycles(&mut nes, 500);
    assert_eq!(counter(&nes), 1500);
    // Set, it is cleared and held.
    load(&mut nes, 0xA000, 0x1E);
    run_cycles(&mut nes, 500);
    assert_eq!(counter(&nes), 0);
    assert_eq!(nes.bus.mapper.cpu_irq_cycle(), None);
    load(&mut nes, 0xA000, 0x0E);
    run_cycles(&mut nes, 21);
    assert_eq!(counter(&nes), 20);
}

#[test]
fn irq_asserts_at_the_dip_switch_count() {
    // Switch C closed, as at the competition: about 6 minutes 15 seconds.
    assert_eq!(IRQ_COUNT, 0x2800_0000);
    for left in [1u32, 2, 3, 1000, 0x12345] {
        let mut nes = console();
        load(&mut nes, 0xA000, 0x00);
        set_counter(&mut nes, IRQ_COUNT - left);
        assert_eq!(cycles_until_irq(&mut nes, 0x20000), Some(u64::from(left)), "{left} left");
        // It stays asserted, and the counter stops.
        run_cycles(&mut nes, 1000);
        assert!(nes.bus.mapper.irq_line());
        assert_eq!(counter(&nes), IRQ_COUNT);
        assert_eq!(nes.bus.mapper.cpu_irq_cycle(), None);
    }
}

#[test]
fn only_bit_4_acknowledges() {
    let mut nes = console();
    unlock(&mut nes);
    load(&mut nes, 0xA000, 0x02);
    set_counter(&mut nes, IRQ_COUNT - 10);
    assert_eq!(cycles_until_irq(&mut nes, 100), Some(10));
    // Writes to the other registers, and to $A000 with bit 4 clear, leave the IRQ asserted.
    load(&mut nes, 0x8000, 0x0E);
    load(&mut nes, 0xE000, 0x01);
    load(&mut nes, 0xC000, 0x10);
    load(&mut nes, 0xA000, 0x04);
    nes.bus.write_access(0x8000, 0x80);
    assert!(nes.bus.mapper.irq_line());
    load(&mut nes, 0xA000, 0x14);
    assert!(!nes.bus.mapper.irq_line());
    assert_eq!(counter(&nes), 0);
    // Cleared again, it counts the whole way from 0.
    let start = nes.cycles();
    load(&mut nes, 0xA000, 0x04);
    assert_eq!(nes.bus.mapper.cpu_irq_cycle(), Some(start + 1 + u64::from(IRQ_COUNT)));
}

#[test]
fn reset_leaves_the_timer_alone() {
    let mut nes = console();
    load(&mut nes, 0xA000, 0x00);
    set_counter(&mut nes, IRQ_COUNT - 5000);
    let start = nes.cycles();
    run_cycles(&mut nes, 1000);
    nes.reset();
    let ran = nes.cycles() - start;
    assert_eq!(u64::from(counter(&nes)), u64::from(IRQ_COUNT - 5000) + ran);
    assert_eq!(cycles_until_irq(&mut nes, 5000), Some(5000 - ran));
}

#[test]
fn restore_checks_the_counter() {
    let mut nes = console();
    let MapperSnapshot::NesEvent { state, chr_ram } = nes.bus.mapper.snapshot() else { panic!() };
    let with = |f: fn(&mut NesEventState)| {
        let mut s = state.clone();
        f(&mut s);
        MapperSnapshot::NesEvent { state: s, chr_ram: chr_ram.clone() }
    };
    assert!(nes.bus.mapper.restore(&with(|s| (s.counter, s.irq_pending) = (IRQ_COUNT, true))).is_ok());
    assert!(nes.bus.mapper.restore(&with(|s| s.counter = IRQ_COUNT - 1)).is_ok());
    for bad in [
        with(|s| s.counter = IRQ_COUNT + 1),
        with(|s| s.counter = IRQ_COUNT),
        with(|s| s.irq_pending = true),
        with(|s| s.mmc1.shift_count = 5),
    ] {
        assert!(matches!(nes.bus.mapper.restore(&bad), Err(MapperError::StateMismatch)), "{bad:?}");
    }
}

// ---------------------------------------------------------------------- IRQ program

const STA_ABS: u8 = 0x8D;
const LSR: u8 = 0x4A;

/// Serial load of A into the register at `addr` (A is shifted out).
fn serial(code: &mut Vec<u8>, addr: u16) {
    let [lo, hi] = addr.to_le_bytes();
    for i in 0..5 {
        code.extend_from_slice(&[STA_ABS, lo, hi]);
        if i < 4 {
            code.push(LSR);
        }
    }
}

/// A program at $E000: it unlocks, starts the timer, and turns NMIs and rendering on; its main
/// loop switches the chip and the banks, keeping the timer running, and reads them and
/// PRG-RAM. The IRQ handler counts IRQs at $12, notes the main loop's count at $13, and
/// acknowledges, after which the timer runs again from 0. Returns the code and the vectors.
///
/// The IRQ can cut the main loop's serial writes: the handler and every round of the main loop
/// begin with a reset of the serial port, so that only the load it cut is lost.
fn irq_program() -> (Vec<u8>, [u16; 3]) {
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A,     // SEI CLD LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0x2C, 0x02, 0x20, 0x10, 0xFB,     // BIT $2002 BPL *-3
        0xA9, 0x3F, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, // $2006 = $3F00
        0xA2, 0x00,                       // LDX #0
        0x8A, 0x8D, 0x07, 0x20, 0xE8, 0xE0, 0x20, 0xD0, 0xF7, // palette 0-31
        0xA9, 0x00,                       // LDA #0
    ];
    serial(&mut code, 0xA000);
    code.extend_from_slice(&[0xA9, 0x10]);
    serial(&mut code, 0xA000); // unlocked, timer held
    code.extend_from_slice(&[0xA9, 0x0E]);
    serial(&mut code, 0x8000); // vertical, PRG mode 3
    code.extend_from_slice(&[0xA9, 0x00]);
    serial(&mut code, 0xA000); // timer running
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0xA9, 0x80, 0x8D, 0x00, 0x20,     // LDA #$80 STA $2000     ; NMI on
        0xA9, 0x1E, 0x8D, 0x01, 0x20,     // LDA #$1E STA $2001     ; rendering on
        0x58,                             // CLI
    ]);
    let main = 0xE000 + code.len() as u16;
    // Reset the serial port (PRG mode 3); INC $10; $A000 = $10 & $0E: a bank of the first
    // chip, or the second chip.
    code.extend_from_slice(&[0xA9, 0x80, 0x8D, 0x00, 0x80, 0xE6, 0x10, 0xA5, 0x10, 0x29, 0x0E]);
    serial(&mut code, 0xA000);
    code.extend_from_slice(&[0xA5, 0x10, 0x4A, 0x29, 0x07]); // LDA $10 LSR AND #7
    serial(&mut code, 0xE000);
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0xAD, 0x00, 0x80, 0x8D, 0x00, 0x03, // LDA $8000 STA $0300  ; the bank at $8000
        0xAD, 0x00, 0xC0, 0x8D, 0x01, 0x03, // LDA $C000 STA $0301
        0xAD, 0x23, 0x61, 0x8D, 0x02, 0x03, // LDA $6123 STA $0302
        0xA5, 0x10, 0x8D, 0x23, 0x61,       // LDA $10 STA $6123
        0x4C, main as u8, (main >> 8) as u8, // JMP main
    ]);
    let nmi = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0x48, 0xE6, 0x11,                 // PHA INC $11
        0xA9, 0x00, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // scroll 0, 0
        0x68, 0x40,                       // PLA RTI
    ]);
    let irq = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0x48, 0xE6, 0x12,                 // PHA INC $12
        0xA9, 0x80, 0x8D, 0x00, 0x80,     // LDA #$80 STA $8000     ; reset the serial port
        0xA5, 0x10, 0x85, 0x13,           // LDA $10 STA $13
        0x29, 0x0E, 0x09, 0x10,           // AND #$0E ORA #$10
    ]);
    serial(&mut code, 0xA000); // acknowledge
    code.extend_from_slice(&[0xA5, 0x10, 0x29, 0x0E]);
    serial(&mut code, 0xA000); // running again
    code.extend_from_slice(&[0x68, 0x40]); // PLA RTI
    (code, [nmi, 0xE000, irq])
}

fn irq_cart() -> Cartridge {
    let (code, vectors) = irq_program();
    Cartridge::from_bytes(&image(0x2000, &code, vectors)).unwrap()
}

/// The board state with the counter as of now: the cycle up to which it was last clocked
/// depends on how often it was brought up to date, which the program cannot see.
fn board_view(nes: &Nes) -> String {
    let MapperSnapshot::NesEvent { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
    state.counter = board(nes).counter_at(nes.cycles());
    state.irq_synced = 0;
    format!("{state:?}")
}

/// Run `cart` with lazy counting and with the counter (and the PPU) caught up in every cycle;
/// both must behave identically. Before each frame from the third on, both counters are moved
/// to `IRQ_COUNT - left(frame)`. Returns the IRQs that the program took.
fn compare_with_lockstep(cart: &Cartridge, frames: u64, left: impl Fn(u64) -> u32) -> u8 {
    let mut lazy = Nes::new(cart).unwrap();
    let mut slow = Nes::new(cart).unwrap();
    slow.bus.set_ppu_lockstep(true);
    for frame in 0..frames {
        if frame >= 2 {
            set_counter(&mut lazy, IRQ_COUNT - left(frame));
            set_counter(&mut slow, IRQ_COUNT - left(frame));
            slow.bus.set_ppu_lockstep(true);
        }
        lazy.run_frame();
        slow.run_frame();
        assert_eq!((lazy.cycles(), lazy.cpu), (slow.cycles(), slow.cpu), "frame {frame}: CPU differs");
        let ram = |n: &Nes| [n.bus.arena.region_dump(Region::Ram), n.bus.arena.region_dump(Region::PrgRam)];
        assert!(ram(&lazy) == ram(&slow), "frame {frame}: RAM differs");
        assert_eq!(board_view(&lazy), board_view(&slow), "frame {frame}: board differs");
        assert!(lazy.frame_buffer() == slow.frame_buffer(), "frame {frame}: pixels differ");
    }
    lazy.bus.peek(0x12)
}

#[test]
fn lazy_counter_matches_one_clocked_every_cycle() {
    // From the next cycle to most of a frame away: the IRQs land all over the main loop.
    let irqs = compare_with_lockstep(&irq_cart(), 40, |f| (f as u32 * 7919) % 28_000 + 1);
    assert!(irqs >= 30, "{irqs} IRQs");
}

#[test]
fn irq_program_runs_both_chips() {
    let mut nes = Nes::new(&irq_cart()).unwrap();
    let mut banks = std::collections::BTreeSet::new();
    for _ in 0..20 {
        nes.run_frame();
        banks.insert((nes.bus.peek(0x0300), nes.bus.peek(0x0301)));
    }
    assert!(nes.bus.peek(0x11) >= 15, "NMIs");
    assert_eq!(nes.bus.peek(0x12), 0, "no IRQ in 20 frames");
    assert!(banks.iter().any(|&(lo, _)| lo < 8) && banks.iter().any(|&(lo, _)| lo >= 8), "{banks:?}");
}

#[test]
fn save_state_keeps_the_running_counter() {
    let cart = irq_cart();
    let mut nes = Nes::new(&cart).unwrap();
    for _ in 0..3 {
        nes.run_frame();
    }
    set_counter(&mut nes, IRQ_COUNT - 40_000);
    // In the middle of a frame, with the counter running.
    for _ in 0..3000 {
        nes.step();
    }
    assert!(nes.bus.mapper.cpu_irq_cycle().is_some());
    let state = nes.save_state();
    let mut loaded = Nes::new(&cart).unwrap();
    loaded.load_state(&state).unwrap();
    assert_eq!(loaded.save_state(), state);
    for frame in 0..4 {
        nes.run_frame();
        loaded.run_frame();
        assert!(nes.save_state() == loaded.save_state(), "frame {frame}");
    }
    assert_eq!(nes.bus.peek(0x12), 1, "one IRQ");
}

#[test]
fn save_state_restores_the_lock_and_registers() {
    let mut nes = console();
    unlock(&mut nes);
    load(&mut nes, 0x8000, 0x0F);
    load(&mut nes, 0xE000, 0x05);
    load(&mut nes, 0xA000, 0x08);
    nes.bus.write_access(0x8000, 1);
    let state = nes.save_state();
    nes.reset();
    load(&mut nes, 0x8000, 0x02);
    load(&mut nes, 0xA000, 0x14);
    nes.load_state(&state).unwrap();
    assert_eq!(prg_windows(&nes), [13, 15]);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    assert_eq!(board(&nes).state().mmc1.shift_count, 1);
    assert_eq!(nes.bus.read_access(0xC000), 15, "fastmem view rebuilt");
}

// ---------------------------------------------------------------------- rendering

fn poke(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr, value);
}

/// With rendering on, the main loop keeps rewriting the mirroring and the CHR mode through the
/// control register, $A000 and $C000 (which must not bank the CHR-RAM), the pattern tables
/// through $2000, and the scroll, so that the writes land anywhere in the lines.
#[test]
fn register_writes_render_like_dot_by_dot() {
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xD8, 0xA2, 0xFF, 0x9A,     // SEI CLD LDX #$FF TXS
        0xA9, 0x1E, 0x8D, 0x01, 0x20,     // LDA #$1E STA $2001
        0xA2, 0x00,                       // LDX #0
    ];
    let main = 0xE000 + code.len() as u16;
    code.extend_from_slice(&[0xE8, 0x8A, 0x29, 0x13]); // INX TXA AND #$13
    serial(&mut code, 0x8000);
    code.extend_from_slice(&[0x8A, 0x49, 0x05]); // TXA EOR #$05
    serial(&mut code, 0xA000);
    code.extend_from_slice(&[0x8A, 0x49, 0x0B]); // TXA EOR #$0B
    serial(&mut code, 0xC000);
    #[rustfmt::skip]
    code.extend_from_slice(&[
        0x8A, 0x8D, 0x05, 0x20, 0x8D, 0x05, 0x20, // TXA STA $2005 STA $2005
        0x29, 0x38, 0x8D, 0x00, 0x20,     // AND #$38 STA $2000
        0x4C, main as u8, (main >> 8) as u8,
    ]);
    let cart = Cartridge::from_bytes(&image(0x2000, &code, [IDLE + 3, 0xE000, IDLE + 3])).unwrap();
    let make = || {
        let mut nes = Nes::new(&cart).unwrap();
        for i in 0..0x2000u16 {
            poke(&mut nes, i, (i.wrapping_mul(29) ^ (i >> 4)) as u8);
        }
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
    // Caught up at every dot: a write that switched the mirroring without catching the PPU
    // up first would show here.
    lockstep.bus.set_ppu_lockstep(true);
    for frame in 0..8 {
        fast.run_frame();
        dots.run_frame();
        lockstep.run_frame();
        assert!(fast.frame_buffer() == dots.frame_buffer(), "frame {frame}: pixels (dots)");
        assert!(fast.frame_buffer() == lockstep.frame_buffer(), "frame {frame}: pixels (lockstep)");
        assert!(fast.save_state() == dots.save_state(), "frame {frame}: state differs");
    }
    assert_ne!(board(&fast).state().mmc1.control, 0x0C, "the loop ran");
}
