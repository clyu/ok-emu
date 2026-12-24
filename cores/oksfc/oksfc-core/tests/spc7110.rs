//! A console with an SPC7110 board: its registers on the bus, the windows on the data ROM in
//! fastmem, the SRAM's enable, and what save states, the reset button and the power switch
//! keep of it.

use oksfc_core::Snes;
use oksfc_core::cart::Cartridge;
use oksfc_core::cpu::Bus as _;
use oksfc_core::spc7110::RTC_HZ;
use oksfc_core::watch::BusWatch;

/// A 5 MiB image for chipset `chipset`, each MiB of it filled with its number, and at the start
/// of the data ROM a directory entry for the documentation's example in mode 0.
fn cart(chipset: u8) -> Cartridge {
    let mut rom = vec![0u8; 0x50_0000];
    for (mib, chunk) in rom.chunks_mut(0x10_0000).enumerate() {
        chunk.fill(mib as u8);
    }
    let h = 0xFFC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC SPC7110 TEST   ");
    rom[h + 0x15] = 0x3A;
    rom[h + 0x16] = chipset;
    rom[h + 0x17] = 0x0D;
    rom[h + 0x18] = 0x03;
    rom[0xFFBF] = 0;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    rom[0x8000] = 0x78;
    let packed = [0x68, 0x91, 0x36, 0x15, 0xF8, 0xBF, 0x42, 0x35, 0x2F, 0x67, 0x3D, 0xB7, 0xAA, 0x05, 0xB4, 0xF7];
    let data = 0x10_0000;
    rom[data..data + 4].copy_from_slice(&[0, 0x00, 0x01, 0x00]);
    rom[data + 0x100..data + 0x100 + packed.len()].copy_from_slice(&packed);
    Cartridge::from_bytes(&rom).unwrap()
}

/// Let `seconds` of the master clock go by.
fn run_seconds(snes: &mut Snes, seconds: u64) {
    let cycles = (snes.bus.timing.master_hz() * seconds as f64).ceil() as u64;
    let end = snes.bus.clock + cycles;
    while snes.bus.clock < end {
        snes.bus.tick(1000);
    }
}

/// The clock's registers from `index`, read through the chip's ports.
fn clock_regs(snes: &mut Snes, index: u8, count: usize) -> Vec<u8> {
    snes.bus.write(0x4840, 1);
    snes.bus.write(0x4841, 0xC);
    snes.bus.write(0x4841, index);
    let v = (0..count).map(|_| snes.bus.read(0x4841)).collect();
    snes.bus.write(0x4840, 0);
    v
}

/// Write the clock's registers from `index` through the chip's ports.
fn set_clock(snes: &mut Snes, index: u8, values: &[u8]) {
    snes.bus.write(0x4840, 1);
    snes.bus.write(0x4841, 3);
    snes.bus.write(0x4841, index);
    for &v in values {
        snes.bus.write(0x4841, v);
    }
    snes.bus.write(0x4840, 0);
}

#[test]
fn the_registers_are_in_every_system_bank() {
    let mut snes = Snes::new(&cart(0xF5), None).unwrap();
    snes.bus.write(0x00_4820, 0x12);
    assert_eq!(snes.bus.read(0x3F_4820), 0x12);
    assert_eq!(snes.bus.read(0xBF_4820), 0x12);
    // An address in the range that holds no register is open bus.
    snes.bus.read(0x00_8000);
    assert_eq!(snes.bus.read(0x00_4819), 0x78);
}

#[test]
fn fastmem_follows_the_data_rom_banks() {
    let mut snes = Snes::new(&cart(0xF9), None).unwrap();
    assert_eq!(snes.bus.arena.read(0xD0_0010), Some(1), "window D: the data ROM's first MiB");
    assert_eq!(snes.bus.arena.read(0xE0_0010), Some(2));
    assert_eq!(snes.bus.arena.read(0xF0_0010), Some(3));
    assert_eq!(snes.bus.map_generation, 0);
    snes.bus.write(0x4831, 3);
    assert_eq!(snes.bus.map_generation, 1, "code compiled from the old pages is stale");
    assert_eq!(snes.bus.arena.read(0xD0_0010), Some(4));
    assert_eq!(snes.bus.arena.read(0x10_8010), Some(4), "the mirror in the system banks");
    assert_eq!(snes.bus.arena.read(0x51_0010), Some(4), "the mirror in banks $40-$7D");
    assert_eq!(snes.bus.read(0xD0_0010), 4);
    snes.bus.write(0x4831, 3);
    assert_eq!(snes.bus.map_generation, 1, "the same bank maps nothing anew");
}

#[test]
fn bank_50_reads_the_stream_as_4800_does() {
    let mut snes = Snes::new(&cart(0xF5), None).unwrap();
    assert_eq!(snes.bus.arena.read(0x50_0000), None, "not memory: it goes the slow way");
    snes.bus.write(0x4806, 0);
    assert_eq!(snes.bus.read(0x480C), 0x80);
    let got: Vec<u8> = [0x50_0000, 0x50_1234, 0x00_4800, 0x50_FFFF].map(|a| snes.bus.read(a)).to_vec();
    assert_eq!(got, b"Test");
}

/// The stream's bytes go to the PPU's memories many at once, but one at a time while a debugger
/// watches: both leave the console the same, with the HDMA of the lines meanwhile.
#[test]
fn the_stream_goes_to_the_ppu_as_one_byte_at_a_time() {
    // Compressed data that does not repeat, and channel 0's HDMA table at $00:9000, whose bytes
    // go to $2100, a line's each, and keep the screen off.
    let mut cart = cart(0xF5);
    let mut seed = 1u32;
    for byte in &mut cart.rom[0x10_0100..0x10_8000] {
        seed = seed.wrapping_mul(0x0801_0005).wrapping_add(1);
        *byte = (seed >> 24) as u8;
    }
    cart.rom[0x9000..0x9003].copy_from_slice(&[0xFF, 0x80, 0x00]);
    // The stream's mode, B-bus address, parameters (the A-bus address goes up, down or stays) and
    // count.
    for (mode, b, params, count) in [
        (2u8, 0x18u8, 0x01u8, 0x6001u16),
        (1, 0x19, 0x10, 0x123),
        (0, 0x22, 0x0A, 0x200),
        (2, 0x04, 0x00, 0x220),
        (0, 0x18, 0x11, 0x1800),
    ] {
        cart.rom[0x10_0000] = mode;
        let [bulk, single] = [false, true].map(|watched| {
            let mut snes = Snes::new(&cart, None).unwrap();
            if watched {
                let mut watch = BusWatch::default();
                watch.add(0x00_5000, 0x00_5000, true, false);
                snes.bus.set_watch(Some(watch)).unwrap();
            }
            for (reg, v) in [(0x2100, 0x80), (0x2115, 0x80), (0x4806, 0)] {
                snes.bus.write(reg, v);
            }
            for (reg, v) in [(0x4300, 0x00), (0x4301, 0x00), (0x4304, 0x00), (0x4308, 0x00), (0x4309, 0x90)] {
                snes.bus.write(reg, v);
            }
            // From where the address wraps soon, whether it goes up or down.
            let from = if params & 0x10 != 0 { 0x10 } else { 0xF0 };
            let from_high = if params & 0x10 != 0 { 0x00 } else { 0xFF };
            for (reg, v) in [(0x4310, params), (0x4311, b), (0x4312, from), (0x4313, from_high), (0x4314, 0x50)] {
                snes.bus.write(reg, v);
            }
            let [lo, hi] = count.to_le_bytes();
            for (reg, v) in [(0x4315, lo), (0x4316, hi), (0x420C, 0x01), (0x420B, 0x02)] {
                snes.bus.write(reg, v);
            }
            snes.bus.idle();
            snes.bus.idle();
            let open_bus = snes.bus.read(0x00_5000);
            assert_eq!([snes.bus.read(0x4315), snes.bus.read(0x4316)], [0, 0], "the transfer is over");
            assert_ne!(snes.bus.read(0x4308), 0x00, "HDMA went on in its table meanwhile");
            (snes.save_state(), open_bus)
        });
        assert!(bulk == single, "{count:X} bytes to $21{b:02X}");
    }
}

#[test]
fn the_sram_answers_only_while_enabled() {
    let mut snes = Snes::new(&cart(0xF5), None).unwrap();
    snes.bus.write(0x00_6010, 0x11);
    snes.bus.write(0x4830, 0x80);
    assert_eq!(snes.bus.read(0x00_6010), 0, "the write found it disabled");
    snes.bus.write(0x30_6010, 0x5A);
    assert_eq!(snes.bus.read(0x80_6010), 0x5A, "the same 8 KiB in every system bank");
    snes.bus.write(0x4830, 0);
    snes.bus.read(0x00_8000);
    assert_eq!(snes.bus.read(0x00_6010), 0x78, "disabled: open bus");
    snes.bus.write(0x4830, 0x80);
    assert_eq!(snes.bus.read(0x00_6010), 0x5A);
}

#[test]
fn a_state_keeps_the_chip_and_its_banks() {
    let mut snes = Snes::new(&cart(0xF9), None).unwrap();
    snes.bus.write(0x4831, 3);
    snes.bus.write(0x4806, 0);
    snes.bus.read(0x4800);
    set_clock(&mut snes, 0xD, &[2]);
    set_clock(&mut snes, 0xF, &[4]);
    let state = snes.save_state();
    let chip = snes.bus.spc7110.clone();
    let next = snes.bus.read(0x4800);
    snes.bus.write(0x4831, 0);
    run_seconds(&mut snes, 2);
    snes.load_state(&state).unwrap();
    assert_eq!(snes.bus.spc7110, chip);
    assert!(snes.save_state() == state, "saving again gives the same state");
    assert_eq!(snes.bus.read(0xD0_0010), 4, "the state's bank is mapped");
    assert_eq!(snes.bus.read(0x4800), next, "the stream goes on from where it was");
}

#[test]
fn the_reset_button_restores_the_registers_and_the_clock_runs_on() {
    let mut snes = Snes::new(&cart(0xF9), None).unwrap();
    snes.bus.write(0x4830, 0x80);
    snes.bus.write(0x00_6000, 0x77);
    snes.bus.write(0x4831, 3);
    set_clock(&mut snes, 0xD, &[2]);
    set_clock(&mut snes, 0xF, &[4]);
    set_clock(&mut snes, 0, &[0, 0]);
    run_seconds(&mut snes, 2);
    snes.reset();
    assert_eq!(snes.bus.read(0x4830), 0);
    assert_eq!(snes.bus.read(0x4831), 0);
    assert_eq!(snes.bus.read(0xD0_0010), 1, "the bank is mapped back");
    run_seconds(&mut snes, 1);
    assert_eq!(clock_regs(&mut snes, 0, 1), [3], "three seconds, across the reset");
    snes.bus.write(0x4830, 0x80);
    assert_eq!(snes.bus.read(0x00_6000), 0x77);
}

#[test]
fn the_power_switch_keeps_the_sram_and_the_clock() {
    let cart = cart(0xF9);
    let mut snes = Snes::new(&cart, None).unwrap();
    assert_eq!(clock_regs(&mut snes, 0, 2), [0, 8], "no battery file: LOST");
    set_clock(&mut snes, 0xD, &[2]);
    set_clock(&mut snes, 0xF, &[4]);
    set_clock(&mut snes, 0, &[0, 0]);
    snes.bus.write(0x4830, 0x80);
    snes.bus.write(0x00_7FFF, 0x99);
    snes.bus.write(0x4831, 3);
    run_seconds(&mut snes, 2);
    snes.power_cycle(&cart).unwrap();
    assert!(snes.bus.clock < 1000, "the master clock started over");
    assert_eq!(snes.bus.read(0x4831), 0, "registers as at power-on");
    assert_eq!(clock_regs(&mut snes, 0, 2), [2, 0]);
    run_seconds(&mut snes, 1);
    assert_eq!(clock_regs(&mut snes, 0, 1), [3], "it goes on counting");
    snes.bus.write(0x4830, 0x80);
    assert_eq!(snes.bus.read(0x00_7FFF), 0x99);
}

#[test]
fn the_clock_counts_the_master_clock_and_only_it() {
    let mut a = Snes::new(&cart(0xF9), None).unwrap();
    set_clock(&mut a, 0xD, &[2]);
    set_clock(&mut a, 0xF, &[4]);
    set_clock(&mut a, 0, &[0, 0]);
    let ticks = a.bus.timing.rtc_ticks((a.bus.timing.master_hz() * 10.0) as u64);
    assert!(ticks.abs_diff(10 * RTC_HZ) <= 1, "{ticks}");
    run_seconds(&mut a, 10);
    assert_eq!(clock_regs(&mut a, 0, 2), [0, 1], "10 seconds");
}

#[test]
fn a_board_without_a_clock_has_none() {
    let mut snes = Snes::new(&cart(0xF5), None).unwrap();
    assert_eq!(snes.bus.rtc_battery(), None);
    snes.bus.write(0x4840, 1);
    snes.bus.write(0x4841, 0xC);
    snes.bus.write(0x4841, 0);
    assert_eq!(snes.bus.read(0x4841), 0);
}
