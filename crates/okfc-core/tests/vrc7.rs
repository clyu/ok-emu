//! Mapper 85 (VRC7a, VRC7b): PRG and CHR banking, the address line that selects the second
//! register of a pair on each board, mirroring, PRG-RAM enable, the IRQ registers (and the lazy
//! counting against a counter clocked in every cycle), the audio as the speaker hears it (its
//! level against the APU among it), and save states.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::vrc7::Vrc7;
use okfc_core::mapper::{Mapper, MapperSnapshot};

/// 8 KiB PRG-ROM banks of the test board (512 KiB, as many as the registers reach).
const PRG_BANKS: usize = 64;
/// 1 KiB CHR-ROM pages (256 KiB, as many as the registers reach).
const CHR_PAGES: usize = 256;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    submapper: u8,
    /// 8 KiB of battery-backed PRG-RAM.
    prg_ram: bool,
    /// 8 KiB of CHR-RAM instead of CHR-ROM.
    chr_ram: bool,
}

/// Like Lagrange Point.
const VRC7A: Header = Header { submapper: 2, prg_ram: true, chr_ram: true };
/// VRC7b with CHR-ROM.
const VRC7B: Header = Header { submapper: 1, prg_ram: false, chr_ram: false };
/// An image that does not say which line the board uses.
const VRC7: Header = Header { submapper: 0, prg_ram: true, chr_ram: false };

/// NES 2.0 image: 8 KiB PRG banks starting with their bank number, 1 KiB CHR pages with their
/// number in the first byte and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { (CHR_PAGES / 8) as u8 };
    let flags6 = 0x50 | u8::from(h.prg_ram) << 1;
    let nvram = if h.prg_ram { 0x70 } else { 0 };
    let chr_ram = if h.chr_ram { 0x07 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom, flags6, 0x58];
    img.extend_from_slice(&[h.submapper << 4, 0, nvram, chr_ram, 0, 0, 0, 0]);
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

/// Where a register at VRC7a's address `addr` is on the board `h`: VRC7b takes A3 for A4.
fn reg(h: Header, addr: u16) -> u16 {
    if h.submapper == 1 && addr & 0x10 != 0 { addr & !0x10 | 0x08 } else { addr }
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &Vrc7 {
    match &nes.bus.mapper {
        Mapper::Vrc7(m) => m,
        _ => panic!("not a VRC7 board"),
    }
}

/// Bank markers at $8000, $A000, $C000 and $E000.
fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
}

/// CHR page visible in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u8; 8] {
    std::array::from_fn(|i| nes.bus.ppu.peek_vram(&nes.bus.mapper, i as u16 * 0x400))
}

/// The CHR registers at $A000-$D010, in window order.
const CHR_REGISTERS: [u16; 8] = [0xA000, 0xA010, 0xB000, 0xB010, 0xC000, 0xC010, 0xD000, 0xD010];

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks() {
    for h in [VRC7A, VRC7B, VRC7] {
        let mut nes = console(h);
        assert_eq!(prg_windows(&nes), [0, 0, 0, 63], "{h:?}: power-on");
        write(&mut nes, 0x8000, 5);
        write(&mut nes, reg(h, 0x8010), 9);
        write(&mut nes, 0x9000, 0x3E);
        assert_eq!(prg_windows(&nes), [5, 9, 62, 63], "{h:?}");
        // Six bits; the registers repeat over their 4 KiB.
        write(&mut nes, 0x8ABC & !0x18, 0x47);
        write(&mut nes, 0x9F00, 0xC1);
        assert_eq!(prg_windows(&nes), [7, 9, 1, 63], "{h:?}");
    }
    // Each board ignores the other board's line.
    let mut a = console(VRC7A);
    write(&mut a, 0x8008, 3);
    assert_eq!(prg_windows(&a), [3, 0, 0, 63], "VRC7a: $8008 is $8000");
    let mut b = console(VRC7B);
    write(&mut b, 0x8010, 3);
    assert_eq!(prg_windows(&b), [3, 0, 0, 63], "VRC7b: $8010 is $8000");
    // Without a submapper, either line selects the second register.
    let mut either = console(VRC7);
    write(&mut either, 0x8008, 3);
    write(&mut either, 0x8010, 4);
    assert_eq!(prg_windows(&either), [0, 4, 0, 63]);
}

#[test]
fn chr_banks() {
    for h in [VRC7B, VRC7] {
        let mut nes = console(h);
        let values: [u8; 8] = std::array::from_fn(|i| 0x80u8.wrapping_add(i as u8 * 37));
        for (addr, v) in CHR_REGISTERS.into_iter().zip(values) {
            write(&mut nes, reg(h, addr), v);
        }
        assert_eq!(chr_windows(&nes), values, "{h:?}");
        assert_eq!(board(&nes).state().chr_banks, values);
    }
}

#[test]
fn chr_ram_is_banked_too() {
    let mut nes = console(VRC7A);
    for (i, addr) in CHR_REGISTERS.into_iter().enumerate() {
        write(&mut nes, addr, 7 - i as u8);
    }
    // 8 KiB: the bank numbers wrap at 8.
    write(&mut nes, 0xA000, 0x0F);
    for w in 0..8u16 {
        nes.bus.mapper.ppu_write(w * 0x400 + 1, 0xA0 + w as u8);
    }
    let page = |n: usize| nes.bus.mapper.chr_peek(n * 0x400 + 1);
    assert_eq!([page(7), page(6), page(5), page(0)], [0xA0, 0xA1, 0xA2, 0xA7]);
}

#[test]
fn audio_ports_leave_the_banks_alone() {
    for h in [VRC7A, VRC7B, VRC7] {
        let mut nes = console(h);
        write(&mut nes, 0x9000, 12);
        write(&mut nes, reg(h, 0x9010), 0x30);
        write(&mut nes, reg(h, 0x9030), 0x0F);
        assert_eq!(prg_windows(&nes), [0, 0, 12, 63], "{h:?}");
    }
}

#[test]
fn mirroring_follows_e000() {
    let mut nes = console(VRC7B);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical);
    let expected =
        [Mirroring::Vertical, Mirroring::Horizontal, Mirroring::SingleScreenLow, Mirroring::SingleScreenHigh];
    for (v, m) in expected.into_iter().enumerate() {
        write(&mut nes, 0xE000, 0xFC | v as u8);
        assert_eq!(nes.bus.mapper.mirroring(), m);
    }
    // Writes to $2000 land in CIRAM where the mirroring says.
    write(&mut nes, 0xE000, 0x01);
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2405), 0x77, "horizontal");
}

#[test]
fn prg_ram_follows_e000_bit_7() {
    let mut nes = console(VRC7A);
    let open_bus = |nes: &mut Nes| {
        // The read of the operand leaves its high byte on the bus.
        nes.bus.read_access(0x0000);
        nes.bus.read_access(0x6000)
    };
    write(&mut nes, 0x6000, 0x5A);
    assert_ne!(open_bus(&mut nes), 0x5A, "disabled at power-on");
    write(&mut nes, 0xE000, 0x80);
    write(&mut nes, 0x6000, 0x5A);
    write(&mut nes, 0x7FFF, 0xA5);
    assert_eq!([nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)], [0x5A, 0xA5]);
    // Disabled again: reads are open bus, writes are lost, the contents stay.
    write(&mut nes, 0xE000, 0x7F);
    write(&mut nes, 0x6000, 0x11);
    assert_eq!(nes.bus.arena.peek(0x6000), Some(0x5A));
    write(&mut nes, 0xE000, 0x80);
    assert_eq!(nes.bus.read_access(0x6000), 0x5A);
    // The battery keeps it.
    let data = nes.battery_ram();
    assert_eq!((data.len(), data[0], data[0x1FFF]), (0x2000, 0x5A, 0xA5));
    // No PRG-RAM: open bus whatever $E000 says.
    let mut none = console(VRC7B);
    write(&mut none, 0xE000, 0x80);
    write(&mut none, 0x6000, 0x5A);
    assert_eq!(none.bus.arena.peek(0x6000), None);
    assert!(none.battery_ram().is_empty());
}

#[test]
fn headers() {
    let make = |h: Header, prg_banks: usize| Cartridge::from_bytes(&image(h, &vec![0; prg_banks * 0x2000])).unwrap();
    for (h, name) in [(VRC7A, "VRC7a"), (VRC7B, "VRC7b"), (VRC7, "VRC7")] {
        let m = Mapper::new(&make(h, 4)).unwrap();
        assert_eq!((m.number(), m.name()), (85, name));
    }
    for banks in [2usize, 8, 32, 64] {
        assert!(Mapper::new(&make(VRC7B, banks)).is_ok(), "{} KiB", banks * 8);
    }
    for banks in [6usize, 128] {
        let err = Mapper::new(&make(VRC7B, banks)).unwrap_err();
        assert!(err.to_string().contains("VRC7 PRG-ROM"), "{} KiB: {err}", banks * 8);
    }
    let err = Mapper::new(&make(Header { submapper: 3, ..VRC7A }, 4)).unwrap_err();
    assert!(err.to_string().contains("submapper"), "{err}");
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

#[test]
fn irq_registers() {
    for h in [VRC7A, VRC7B] {
        let mut nes = console(h);
        nes.bus.end_cycle();
        // The latch is the second register of $E000; the first one is the control register.
        write(&mut nes, reg(h, 0xE010), 0xF0);
        assert_eq!(board(&nes).state().irq.latch, 0xF0);
        assert_eq!(board(&nes).state().control, 0, "{h:?}");
        // Cycle mode, enabled; the acknowledgement stops it (A clear).
        write(&mut nes, 0xF000, 0x06);
        assert_eq!(cycles_until_irq(&mut nes, 100), Some(17), "{h:?}");
        write(&mut nes, reg(h, 0xF010), 0x00);
        assert!(!nes.bus.mapper.irq_line());
        assert_eq!(cycles_until_irq(&mut nes, 1000), None, "{h:?}");
        // Scanline mode: 256 - $F0 lines of 113 2/3 cycles.
        write(&mut nes, 0xF000, 0x03);
        assert_eq!(cycles_until_irq(&mut nes, 3000), Some((16 * 341u64).div_ceil(3) + 1), "{h:?}");
    }
}

/// A program whose IRQ handler counts IRQs at $11, acknowledges them and switches the CHR bank
/// of $0000 and the PRG bank at $8000, while the main loop reads the PRG bank and writes
/// PRG-RAM. The IRQ counter runs with `latch` and `control`.
fn irq_program(h: Header, latch: u8, control: u8) -> Cartridge {
    let [e010_lo, e010_hi] = reg(h, 0xE010).to_le_bytes();
    let [f010_lo, f010_hi] = reg(h, 0xF010).to_le_bytes();
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0xA9, 0x80, 0x8D, 0x00, 0xE0,     // LDA #$80 STA $E000     ; PRG-RAM on
        0xA9, latch, 0x8D, e010_lo, e010_hi, // LDA #latch STA $E010
        0xA9, control, 0x8D, 0x00, 0xF0,  // LDA #control STA $F000
        0x58,                             // CLI
    ];
    let main = 0xE000 + code.len() as u16;
    let [main_lo, main_hi] = main.to_le_bytes();
    #[rustfmt::skip]
    code.extend([
        0xE6, 0x10, 0xAD, 0x00, 0x80,     // INC $10 LDA $8000
        0x8D, 0x00, 0x03, 0xA5, 0x10,     // STA $0300 LDA $10
        0x8D, 0x10, 0x60,                 // STA $6010
        0x4C, main_lo, main_hi,           // JMP main
    ]);
    let irq = 0xE000 + code.len() as u16;
    #[rustfmt::skip]
    code.extend([
        0x48, 0xE6, 0x11,                 // PHA INC $11
        0x8D, f010_lo, f010_hi,           // STA $F010
        0xA5, 0x11, 0x8D, 0x00, 0xA0,     // LDA $11 STA $A000
        0x29, 0x3F, 0x8D, 0x00, 0x80,     // AND #$3F STA $8000
        0x68, 0x40,                       // PLA RTI
    ]);
    let rti = 0xE000 + code.len() as u16;
    code.push(0x40);
    let mut prg = idle_prg();
    let last = (PRG_BANKS - 1) * 0x2000;
    prg[last..last + code.len()].copy_from_slice(&code);
    let ([rti_lo, rti_hi], [irq_lo, irq_hi]) = (rti.to_le_bytes(), irq.to_le_bytes());
    prg[last + 0x1FFA..].copy_from_slice(&[rti_lo, rti_hi, 0x00, 0xE0, irq_lo, irq_hi]);
    Cartridge::from_bytes(&image(h, &prg)).unwrap()
}

/// The board state with the counter as of now: the cycle up to which it was last clocked
/// depends on how often it was brought up to date, which the program cannot see.
fn board_view(nes: &Nes) -> String {
    let MapperSnapshot::Vrc7 { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
    state.irq = state.irq.at(nes.cycles());
    state.irq.synced = 0;
    format!("{state:?}")
}

#[test]
fn lazy_counter_matches_one_clocked_every_cycle() {
    // Every 32 lines, every 256 cycles, and an IRQ storm.
    for (latch, control) in [(0xE0u8, 0x03u8), (0x00, 0x07), (0xFC, 0x07)] {
        for h in [VRC7A, VRC7B] {
            let cart = irq_program(h, latch, control);
            let mut lazy = Nes::new(&cart).unwrap();
            let mut slow = Nes::new(&cart).unwrap();
            slow.bus.set_ppu_lockstep(true);
            let what = format!("{h:?}, latch ${latch:02X}, control ${control:02X}");
            for frame in 0..6 {
                lazy.run_frame();
                slow.run_frame();
                assert_eq!((lazy.cycles(), lazy.cpu), (slow.cycles(), slow.cpu), "{what}: frame {frame}: CPU differs");
                let ram = |n: &Nes| n.bus.arena.region_dump(Region::Ram);
                assert!(ram(&lazy) == ram(&slow), "{what}: frame {frame}: RAM differs");
                assert_eq!(board_view(&lazy), board_view(&slow), "{what}: frame {frame}: board differs");
            }
            // The program ran and took IRQs.
            let (loops, irqs) = (lazy.bus.peek(0x10), lazy.bus.peek(0x11));
            assert!(irqs != 0 && loops != 0, "{what}: {loops} loops, {irqs} IRQs");
            if h.prg_ram {
                assert!(lazy.bus.peek(0x6010).abs_diff(loops) <= 1, "{what}: PRG-RAM");
            }
        }
    }
}

#[test]
fn save_state_keeps_the_counter_and_the_banks() {
    let cart = irq_program(VRC7A, 0xF9, 0x03);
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
    assert_eq!(board_view(&loaded), board_view(&nes));
    for frame in 0..4 {
        nes.run_frame();
        loaded.run_frame();
        assert!(nes.save_state() == loaded.save_state(), "frame {frame}");
        assert!(nes.frame_buffer() == loaded.frame_buffer(), "frame {frame}");
    }
    // Power-on clears the registers.
    nes.power_on();
    // (The program replaced the marker of the last bank.)
    assert_eq!(prg_windows(&nes)[..3], [0, 0, 0]);
    assert_eq!(board(&nes).state().control, 0);
    assert!(!board(&nes).state().irq.enabled);
}

// ---------------------------------------------------------------------- audio

/// Root mean square of the samples.
fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
}

/// The audio of the next `frames` frames.
fn audio_of_frames(nes: &mut Nes, frames: usize) -> Vec<f32> {
    nes.take_audio();
    for _ in 0..frames {
        nes.run_frame();
    }
    nes.take_audio()
}

/// Write the chip's register `r` through the ports of board `h`.
fn opll(nes: &mut Nes, h: Header, r: u8, value: u8) {
    write(nes, reg(h, 0x9010), r);
    write(nes, reg(h, 0x9030), value);
}

/// bbbradsmith's db_vrc7 (nes-audio-tests): an APU pulse at volume 15 and a VRC7 pseudo-square
/// at full volume, both at 440 Hz. Measured on Lagrange Point: 11.3 and 10.9 dB louder,
/// comparing the RMS of the two tones without the start of the note.
#[test]
fn pseudo_square_against_an_apu_pulse() {
    let h = VRC7A;
    let mut nes = console(h);
    write(&mut nes, 0x4015, 0x0F);
    write(&mut nes, 0x4017, 0x40);
    write(&mut nes, 0x4000, 0xBF);
    write(&mut nes, 0x4002, 253);
    write(&mut nes, 0x4003, 0xF0);
    audio_of_frames(&mut nes, 20);
    let apu = rms(&audio_of_frames(&mut nes, 100));
    write(&mut nes, 0x4000, 0x30);
    write(&mut nes, 0xE000, 0x40);
    write(&mut nes, 0xE000, 0x00);
    // Modulator x2 at 50%, full feedback; carrier x1; both sustained, fast attack, no decay.
    for (reg, v) in [0x22u8, 0x21, 0x20, 0x07, 0xF0, 0xF0, 0x0F, 0x0F].into_iter().enumerate() {
        opll(&mut nes, h, reg as u8, v);
    }
    opll(&mut nes, h, 0x30, 0x00);
    opll(&mut nes, h, 0x10, (290 & 0xFF) as u8);
    opll(&mut nes, h, 0x20, (290 >> 8) as u8 | 4 << 1 | 0x10);
    audio_of_frames(&mut nes, 20);
    let vrc7 = rms(&audio_of_frames(&mut nes, 100));
    let db = 20.0 * (vrc7 / apu).log10();
    assert!((db - 11.1).abs() < 0.3, "{db} dB");
}

/// Key a note on channel `ch` with instrument `instrument` at full volume.
fn note(nes: &mut Nes, h: Header, ch: u8, instrument: u8, fnum: u16, block: u8) {
    opll(nes, h, 0x30 + ch, instrument << 4);
    opll(nes, h, 0x10 + ch, fnum as u8);
    opll(nes, h, 0x20 + ch, 0x10 | block << 1 | (fnum >> 8) as u8);
}

#[test]
fn channels_are_heard_through_either_board() {
    for h in [VRC7A, VRC7B, VRC7] {
        let mut nes = console(h);
        assert!(rms(&audio_of_frames(&mut nes, 2)) < 1e-6, "{h:?}: silent at power-on");
        // The flute at about 440 Hz on channel 2.
        note(&mut nes, h, 2, 4, 290, 4);
        let on = rms(&audio_of_frames(&mut nes, 10));
        assert!(on > 0.02, "{h:?}: {on}");
        // Key-off: the release fades it out.
        opll(&mut nes, h, 0x22, 0x09);
        audio_of_frames(&mut nes, 60);
        let off = rms(&audio_of_frames(&mut nes, 5));
        assert!(off < on / 100.0, "{h:?}: {off}");
    }
}

#[test]
fn each_board_has_its_own_ports() {
    // VRC7a: A3 is not connected, so $9008 is the PRG register at $9000.
    let mut a = console(VRC7A);
    write(&mut a, 0x9008, 5);
    assert_eq!(prg_windows(&a)[2], 5);
    write(&mut a, 0x9010, 0x30);
    write(&mut a, 0x9030, 0x7F);
    assert_eq!(board(&a).state().audio.channels[0].instrument, 7);
    // VRC7b: the other way round.
    let mut b = console(VRC7B);
    write(&mut b, 0x9010, 6);
    assert_eq!(prg_windows(&b)[2], 6);
    write(&mut b, 0x9008, 0x31);
    write(&mut b, 0x9028, 0x7F);
    assert_eq!(board(&b).state().audio.channels[1].instrument, 7);
    assert_eq!(prg_windows(&b)[2], 6);
}

#[test]
fn e000_bit_6_holds_the_audio_in_reset() {
    let h = VRC7A;
    let mut nes = console(h);
    note(&mut nes, h, 0, 4, 290, 4);
    assert!(rms(&audio_of_frames(&mut nes, 5)) > 0.02);
    // The other bits of $E000 work as before.
    write(&mut nes, 0xE000, 0x41);
    assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal);
    // Silent, with the registers cleared and the ports ignored.
    note(&mut nes, h, 1, 4, 290, 4);
    audio_of_frames(&mut nes, 30);
    assert!(rms(&audio_of_frames(&mut nes, 5)) < 1e-4);
    let audio = &board(&nes).state().audio;
    assert!(audio.reset && !audio.channels[0].key && !audio.channels[1].key);
    write(&mut nes, 0xE000, 0x01);
    note(&mut nes, h, 1, 4, 290, 4);
    assert!(rms(&audio_of_frames(&mut nes, 5)) > 0.02);
}

#[test]
fn save_state_keeps_the_audio() {
    let h = VRC7B;
    let mut nes = console(h);
    // The custom instrument on one channel, vibrato and tremolo on others.
    for (reg, v) in [0x61u8, 0x21, 0x1A, 0x07, 0xF2, 0xF4, 0x14, 0x16].into_iter().enumerate() {
        opll(&mut nes, h, reg as u8, v);
    }
    note(&mut nes, h, 0, 0, 0x150, 3);
    note(&mut nes, h, 3, 10, 0x1C0, 5);
    note(&mut nes, h, 5, 15, 0x0A0, 2);
    for _ in 0..3 {
        nes.run_frame();
    }
    for _ in 0..3000 {
        nes.step();
    }
    let state = nes.save_state();
    let mut loaded = console(h);
    loaded.load_state(&state).unwrap();
    assert_eq!(loaded.save_state(), state);
    loaded.take_audio();
    for frame in 0..4 {
        nes.run_frame();
        loaded.run_frame();
        assert!(nes.save_state() == loaded.save_state(), "frame {frame}");
    }
    assert!(rms(&loaded.take_audio()) > 0.02);
}
