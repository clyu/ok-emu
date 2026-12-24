//! A console with an S-DD1 board: its registers on the bus, its banks in fastmem, DMA that it
//! unpacks, the SRAM, and what save states and the reset button keep of it.

use oksfc_core::Snes;
use oksfc_core::arena::Region;
use oksfc_core::cart::Cartridge;
use oksfc_core::cpu::Bus as _;
use oksfc_core::patch::RomPatch;
use oksfc_core::watch::BusWatch;

/// Compressed data at $C2:1000 (ROM offset $21000 with the banks of power-on): two planes, a
/// less probable symbol and nothing but runs after it. Plane 0's first row is $AA, which makes
/// 1 the more probable symbol of context 0 only; the 8 bits of the row above put the second
/// row's in others, so it is 0, as plane 1 is.
const PACKED: u32 = 0xC2_1000;

/// A 4 MiB image with Star Ocean's header (map mode $32, chipset $45, 8 KiB of SRAM), each MiB
/// filled with its number but for the compressed data and the byte at $4802.
fn cart() -> Cartridge {
    let mut rom = vec![0u8; 0x40_0000];
    for (mib, chunk) in rom.chunks_mut(0x10_0000).enumerate() {
        chunk.fill(mib as u8);
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC S-DD1 TEST     ");
    rom[h + 0x15] = 0x32;
    rom[h + 0x16] = 0x45;
    rom[h + 0x17] = 0x0C;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    rom[0] = 0x78;
    rom[0x4802] = 0x5A;
    rom[0x2_1000] = 0x08;
    Cartridge::from_bytes(&rom).unwrap()
}

/// Have channel 1 move `count` bytes from `src`, its A-bus address fixed, to WRAM at $1000
/// through the WRAM port.
fn dma_to_wram(snes: &mut Snes, src: u32, count: u16) {
    for (reg, v) in [(0x2181, 0x00), (0x2182, 0x10), (0x2183, 0x00)] {
        snes.bus.write(reg, v);
    }
    let [lo, hi, bank] = [src as u8, (src >> 8) as u8, (src >> 16) as u8];
    for (reg, v) in [(0x4310, 0x08), (0x4311, 0x80), (0x4312, lo), (0x4313, hi), (0x4314, bank)] {
        snes.bus.write(reg, v);
    }
    snes.bus.write(0x4315, count as u8);
    snes.bus.write(0x4316, (count >> 8) as u8);
    snes.bus.write(0x420B, 0x02);
    // DMA starts at the second cycle after the write.
    snes.bus.idle();
    snes.bus.idle();
}

fn wram(snes: &Snes, n: usize) -> Vec<u8> {
    snes.bus.arena.region(Region::Wram)[0x1000..0x1000 + n].to_vec()
}

#[test]
fn the_registers_are_in_every_system_bank() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.bus.write(0x00_4804, 0xFF);
    assert_eq!(snes.bus.read(0xBF_4804), 0x8F, "bits 4-6 are not there");
    snes.bus.write(0x80_4800, 0x81);
    assert_eq!(snes.bus.read(0x3F_4800), 0x81);
    assert_eq!(snes.bus.read(0x00_4802), 0x5A, "the ROM byte at its offset");
    snes.bus.read(0x00_8000);
    assert_eq!(snes.bus.read(0x00_4810), 0x78, "after the registers: open bus");
}

#[test]
fn fastmem_follows_the_banks() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    assert_eq!(snes.bus.arena.read(0xC0_0010), Some(0));
    assert_eq!(snes.bus.arena.read(0xF0_0010), Some(3));
    assert_eq!(snes.bus.map_generation, 0);
    snes.bus.write(0x4804, 3);
    snes.bus.map_rom().unwrap();
    assert_eq!(snes.bus.map_generation, 1, "code compiled from the old pages is stale");
    assert_eq!(snes.bus.arena.read(0xC0_0010), Some(3));
    assert_eq!(snes.bus.arena.read(0x00_8010), Some(0), "LoROM stays");
    assert_eq!(snes.bus.arena.read(0x20_8010), Some(1), "banks $20-$3F: the second MiB");
    snes.bus.write(0x4805, 0x81);
    assert_eq!(snes.bus.arena.read(0x20_8010), Some(0), "bit 7: banks $00-$1F's");
    assert_eq!(snes.bus.arena.read(0xD0_0010), Some(1));
    assert_eq!(snes.bus.arena.read(0xA0_8010), Some(1), "$4807 rules banks $A0-$BF");
    snes.bus.write(0x4806, 2);
    assert_eq!(snes.bus.map_generation, 2, "the same bank maps nothing anew");
    assert_eq!(snes.bus.arena.read(0x40_8000), None, "no ROM in $40-$7D");
}

/// The 4 MiB of ROM repeat in the blocks from 4 on.
#[test]
fn banks_are_mapped_once_they_are_read_unless_they_are_back_by_then() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    let shown = |snes: &Snes| [0xC0_0010, 0xD0_0010, 0xE0_0010, 0xF0_0010].map(|a| snes.bus.arena.read(a));
    let at_first = shown(&snes);
    assert_eq!(at_first, [0, 1, 2, 3].map(Some));
    snes.bus.write(0x4806, 1);
    snes.bus.write(0x4807, 0);
    assert!(snes.bus.rom_put_off());
    assert_eq!(shown(&snes), [Some(0), Some(1), None, None], "not what the banks showed before");
    assert_eq!([0xE0_0010, 0xF0_0010].map(|a| snes.bus.peek(a)), [1, 0], "a debugger sees the new banks");
    assert_eq!(snes.bus.map_generation, 0);
    snes.bus.write(0x4807, 3);
    assert_eq!(shown(&snes), [Some(0), Some(1), None, Some(3)], "$F0-$FF are back");
    snes.bus.write(0x4806, 2);
    assert!(!snes.bus.rom_put_off());
    assert_eq!((shown(&snes), snes.bus.map_generation), (at_first, 0), "back without a mapping");

    snes.bus.write(0x4806, 1);
    snes.bus.write(0x4807, 4);
    assert_eq!(snes.bus.read(0xE0_0010), 1, "a read has them all mapped");
    assert!(!snes.bus.rom_put_off());
    assert_eq!((shown(&snes), snes.bus.map_generation), ([0, 1, 1, 0].map(Some), 1));
    snes.bus.write(0x4807, 0);
    assert_eq!(shown(&snes)[3], None);
    snes.bus.map_rom().unwrap();
    assert_eq!((shown(&snes)[3], snes.bus.map_generation), (Some(0), 1), "the same ROM needs no mapping");
}

/// DMA from pages that are yet to be mapped reads what the banks show now.
#[test]
fn dma_reads_the_banks_that_were_just_switched() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.bus.write(0x4806, 1);
    dma_to_wram(&mut snes, 0xE0_0010, 4);
    assert_eq!(wram(&snes, 4), [1; 4]);
    snes.bus.write(0x4806, 0);
    snes.bus.write(0x4800, 0x02);
    snes.bus.write(0x4801, 0x02);
    dma_to_wram(&mut snes, PACKED + 0x20_0000, 4);
    assert_eq!(wram(&snes, 4), [0xAA, 0x00, 0x00, 0x00], "unpacked");
}

/// Cheats and watches are of the pages as they are mapped.
#[test]
fn cheats_and_watches_hold_in_banks_that_are_switched() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    let patch = RomPatch { addr: 0xE0_0010, value: 0x77, compare: Some(1) };
    snes.bus.write(0x4806, 1);
    snes.bus.set_rom_patches(&[patch]).unwrap();
    assert_eq!([0xE0_0010, 0xE0_0011].map(|a| snes.bus.read(a)), [0x77, 1], "patched after the switch");
    snes.bus.write(0x4806, 3);
    assert_eq!([0xE0_0010, 0xE0_0011].map(|a| snes.bus.read(a)), [3, 3], "the patch is of another bank's byte");
    snes.bus.write(0x4806, 1);
    assert_eq!([0xE0_0010, 0xE0_0011].map(|a| snes.bus.peek(a)), [0x77, 1], "a debugger sees the patch");
    snes.bus.set_rom_patches(&[]).unwrap();

    snes.bus.write(0x4806, 3);
    let mut watch = BusWatch::default();
    watch.add(0xE0_0010, 0xE0_0010, true, false);
    snes.bus.set_watch(Some(watch)).unwrap();
    for (bank, value) in [(None, 3), (Some(1), 1)] {
        if let Some(bank) = bank {
            snes.bus.write(0x4806, bank);
        }
        assert_eq!(snes.bus.read(0xE0_0010), value);
        let hit = snes.bus.watch.as_mut().unwrap().hit.take();
        assert_eq!(hit.map(|h| (h.addr, h.value)), Some((0xE0_0010, value)));
    }
    snes.bus.set_watch(None).unwrap();
    assert_eq!(snes.bus.arena.read(0xE0_0010), Some(1), "the fast way again");
}

#[test]
fn dma_from_rom_is_unpacked_while_both_bits_are_set() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.bus.write(0x4800, 0x02);
    snes.bus.write(0x4801, 0x02);
    dma_to_wram(&mut snes, PACKED, 16);
    assert_eq!(wram(&snes, 4), [0xAA, 0x00, 0x00, 0x00]);
    assert_eq!(snes.bus.read(0x4801), 0, "the channel's bit clears after its transfer");
    assert_eq!(snes.bus.read(0x4800), 0x02, "$4800 keeps it");
    // Without the bit in $4801, the data as it is in ROM.
    dma_to_wram(&mut snes, PACKED, 4);
    assert_eq!(wram(&snes, 4), [0x08, 0x08, 0x08, 0x08]);
    // Another channel's bits leave channel 1's transfer as it is.
    snes.bus.write(0x4800, 0xFD);
    snes.bus.write(0x4801, 0xFF);
    dma_to_wram(&mut snes, PACKED, 4);
    assert_eq!(wram(&snes, 4), [0x08, 0x08, 0x08, 0x08]);
    assert_eq!(snes.bus.read(0x4801), 0xFF, "only an unpacked transfer clears its bit");
}

#[test]
fn every_transfer_starts_the_data_anew() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.bus.write(0x4800, 0x02);
    for _ in 0..2 {
        snes.bus.write(0x4801, 0x02);
        dma_to_wram(&mut snes, PACKED, 2);
        assert_eq!(wram(&snes, 2), [0xAA, 0x00]);
    }
}

/// Unpacked bytes go to the PPU's memories and WRAM many at once, but one at a time while a
/// debugger watches: both leave the console the same, with the HDMA of the lines meanwhile.
#[test]
fn unpacked_bytes_go_out_as_one_at_a_time() {
    // Compressed data that does not repeat at $C2:2000, and channel 0's HDMA table at $00:9000,
    // whose bytes go to $2100, a line's each, and keep the screen off.
    let mut cart = cart();
    let mut seed = 1u32;
    for byte in &mut cart.rom[0x2_2000..0x2_A000] {
        seed = seed.wrapping_mul(0x0801_0005).wrapping_add(1);
        *byte = (seed >> 24) as u8;
    }
    cart.rom[0x1000..0x1003].copy_from_slice(&[0xFF, 0x80, 0x00]);
    // B-bus address, parameters with a fixed A-bus address, count, and VRAM's step ($2115): of a
    // word after its high byte, its low one, of 32 words, and with the address's bits moved.
    for (b, params, count, vmain) in [
        (0x18u8, 0x09u8, 0x6001u16, 0x80u8),
        (0x18, 0x09, 0x1235, 0x00),
        (0x18, 0x09, 0x1235, 0x81),
        (0x18, 0x09, 0x1235, 0x84),
        (0x19, 0x08, 0x123, 0x80),
        (0x22, 0x0A, 0x200, 0x80),
        (0x04, 0x08, 0x220, 0x80),
        (0x80, 0x08, 0x6001, 0x80),
    ] {
        let [bulk, single] = [false, true].map(|watched| {
            let mut snes = Snes::new(&cart, None).unwrap();
            if watched {
                let mut watch = BusWatch::default();
                watch.add(0x00_5000, 0x00_5000, true, false);
                snes.bus.set_watch(Some(watch)).unwrap();
            }
            for (reg, v) in [(0x2100, 0x80), (0x2115, vmain), (0x4800, 0x02), (0x4801, 0x02)] {
                snes.bus.write(reg, v);
            }
            // The ends of VRAM and WRAM, which the longest transfers pass.
            for (reg, v) in [(0x2117, 0x70), (0x2182, 0xF0), (0x2183, 0x01)] {
                snes.bus.write(reg, v);
            }
            for (reg, v) in [(0x4300, 0x00), (0x4301, 0x00), (0x4304, 0x00), (0x4308, 0x00), (0x4309, 0x90)] {
                snes.bus.write(reg, v);
            }
            let [lo, hi] = count.to_le_bytes();
            for (reg, v) in [(0x4310, params), (0x4311, b), (0x4312, 0x00), (0x4313, 0x20), (0x4314, 0xC2)] {
                snes.bus.write(reg, v);
            }
            for (reg, v) in [(0x4315, lo), (0x4316, hi), (0x420C, 0x01), (0x420B, 0x02)] {
                snes.bus.write(reg, v);
            }
            snes.bus.idle();
            snes.bus.idle();
            let open_bus = snes.bus.read(0x00_5000);
            assert_eq!(snes.bus.read(0x4801), 0, "the transfer is over");
            assert_ne!(snes.bus.read(0x4308), 0x00, "HDMA went on in its table meanwhile");
            (snes.save_state(), open_bus)
        });
        assert!(bulk == single, "{count:X} bytes to $21{b:02X}, $2115 {vmain:02X}");
    }
}

#[test]
fn the_sram_is_in_the_system_banks_and_banks_70_to_73() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.bus.write(0x00_6010, 0x11);
    assert_eq!(snes.bus.read(0x70_0010), 0x11);
    assert_eq!(snes.bus.read(0x73_E010), 0x11, "8 KiB repeat over the banks");
    assert_eq!(snes.bus.arena.read(0xBF_6010), Some(0x11), "fastmem");
    snes.bus.write(0x71_1FFF, 0x22);
    assert_eq!(snes.bus.read(0x80_7FFF), 0x22);
}

#[test]
fn a_state_keeps_the_registers_and_the_reset_button_restores_them() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.bus.write(0x4804, 3);
    snes.bus.write(0x4800, 0x05);
    snes.bus.write(0x4801, 0x01);
    let state = snes.save_state();
    let chip = snes.bus.sdd1.clone();
    snes.bus.write(0x4804, 0);
    snes.bus.write(0x4801, 0);
    snes.load_state(&state).unwrap();
    assert_eq!(snes.bus.sdd1, chip);
    assert!(snes.save_state() == state, "saving again gives the same state");
    assert_eq!(snes.bus.read(0xC0_0010), 3, "the state's bank is mapped");
    snes.reset();
    assert_eq!([0x4800, 0x4801, 0x4804].map(|r| snes.bus.read(r)), [0, 0, 0]);
    assert_eq!(snes.bus.read(0xC0_0010), 0, "the bank is mapped back");
}
