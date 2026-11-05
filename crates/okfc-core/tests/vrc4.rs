//! Mappers 21, 22, 23 and 25 (VRC2a-c, VRC4a-f): the address lines that each board feeds the
//! chip's register selects (and both rows at once without a submapper), PRG banking and the
//! VRC4's swap mode, the CHR registers' halves (and the VRC2a's halved bank numbers), mirroring,
//! PRG-RAM (its enable and the range the VRC4 decodes), what the VRC2 reads at $6000-$6FFF (the
//! one-bit latch, or the VRC2a's grounded input), the IRQ registers (and the lazy counting
//! against a counter clocked in every cycle), and save states.

use okfc_core::Nes;
use okfc_core::arena::Region;
use okfc_core::cart::{Cartridge, Mirroring};
use okfc_core::mapper::vrc4::{SerialInput, Vrc4};
use okfc_core::mapper::{Mapper, MapperSnapshot};

/// 8 KiB PRG-ROM banks of the test board (256 KiB, as many as the registers reach).
const PRG_BANKS: usize = 32;

/// What the header of the test image says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    mapper: u16,
    submapper: u8,
    /// PRG-RAM in bytes (battery-backed if 8 KiB).
    prg_ram: usize,
    /// 8 KiB of CHR-RAM instead of CHR-ROM.
    chr_ram: bool,
}

impl Header {
    const fn new(mapper: u16, submapper: u8, prg_ram: usize) -> Self {
        Self { mapper, submapper, prg_ram, chr_ram: false }
    }

    fn vrc2(self) -> bool {
        self.mapper == 22 || self.submapper >= 3
    }

    /// Bits of a CHR register.
    fn chr_register_bits(self) -> u16 {
        if self.vrc2() { 8 } else { 9 }
    }

    /// How far the board shifts the CHR registers (VRC2a: their bit 0 does not reach the CHR
    /// memory).
    fn chr_shift(self) -> u16 {
        u16::from(self.mapper == 22)
    }

    /// 1 KiB CHR-ROM pages: as many as the registers reach.
    fn chr_pages(self) -> usize {
        1 << (self.chr_register_bits() - self.chr_shift())
    }

    /// The CPU address lines that drive the chip's A0 and A1 (the lower row without a
    /// submapper).
    fn lines(self) -> (u16, u16) {
        let higher = self.submapper == 2 || self.submapper == 4;
        match (self.mapper, higher) {
            (21, false) => (1, 2),
            (21, true) => (6, 7),
            (23, false) => (0, 1),
            (23, true) => (2, 3),
            (22 | 25, false) => (1, 0),
            _ => (3, 2),
        }
    }
}

/// Like Wai Wai World 2.
const VRC4A: Header = Header::new(21, 1, 0);
/// Like TwinBee 3.
const VRC2A: Header = Header::new(22, 0, 0);
/// Like Ganbare Goemon Gaiden 2.
const VRC4C: Header = Header::new(21, 2, 0x2000);
const VRC4F: Header = Header::new(23, 1, 0);
/// Like Crisis Force.
const VRC4E: Header = Header::new(23, 2, 0x800);
/// Like Contra.
const VRC2B: Header = Header::new(23, 3, 0);
/// Like Gradius II.
const VRC4B: Header = Header::new(25, 1, 0x800);
/// Like Teenage Mutant Ninja Turtles.
const VRC4D: Header = Header::new(25, 2, 0);
/// Like Ganbare Goemon Gaiden.
const VRC2C: Header = Header::new(25, 3, 0x2000);

const VRC4S: [Header; 6] = [VRC4A, VRC4C, VRC4F, VRC4E, VRC4B, VRC4D];
const VRC2S: [Header; 3] = [VRC2A, VRC2B, VRC2C];
const ALL: [Header; 9] = [VRC4A, VRC4C, VRC2A, VRC4F, VRC4E, VRC2B, VRC4B, VRC4D, VRC2C];

/// NES 2.0 image: 8 KiB PRG banks starting with their bank number, 1 KiB CHR pages with their
/// number in the first two bytes and a pattern elsewhere.
fn image(h: Header, prg: &[u8]) -> Vec<u8> {
    let chr_rom = if h.chr_ram { 0 } else { (h.chr_pages() / 8) as u16 };
    let battery = h.prg_ram == 0x2000;
    let flags6 = (h.mapper as u8 & 0x0F) << 4 | u8::from(battery) << 1;
    let flags7 = h.mapper as u8 & 0xF0 | 0x08;
    let shift = |len: usize| if len == 0 { 0 } else { (len / 64).trailing_zeros() as u8 };
    let (ram, nvram) = if battery { (0, shift(h.prg_ram)) } else { (shift(h.prg_ram), 0) };
    let chr_ram = if h.chr_ram { 0x07 } else { 0 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, (prg.len() / 0x4000) as u8, chr_rom as u8, flags6, flags7];
    img.extend_from_slice(&[h.submapper << 4, (chr_rom >> 8) as u8 & 0x0F, nvram << 4 | ram, chr_ram, 0, 0, 0, 0]);
    img.extend_from_slice(prg);
    if !h.chr_ram {
        for page in 0..h.chr_pages() {
            img.extend_from_slice(&(page as u16).to_le_bytes());
            img.extend((2..0x400u32).map(|i| (i.wrapping_mul(29) ^ (i >> 4) ^ (page as u32 * 13)) as u8));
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

/// Where the board `h` has the chip's register `addr` ($x000-$x003).
fn reg(h: Header, addr: u16) -> u16 {
    let (a0, a1) = h.lines();
    addr & 0xF000 | (addr & 1) << a0 | (addr >> 1 & 1) << a1
}

fn write(nes: &mut Nes, addr: u16, value: u8) {
    nes.bus.write_access(addr, value);
}

fn board(nes: &Nes) -> &Vrc4 {
    match &nes.bus.mapper {
        Mapper::Vrc4(m) => m,
        _ => panic!("not a VRC2/VRC4 board"),
    }
}

/// Bank markers at $8000, $A000, $C000 and $E000.
fn prg_windows(nes: &Nes) -> [u8; 4] {
    [0x8000, 0xA000, 0xC000, 0xE000].map(|a| nes.bus.peek(a))
}

/// CHR page visible in each 1 KiB window of the pattern tables.
fn chr_windows(nes: &Nes) -> [u16; 8] {
    let peek = |addr: u16| nes.bus.ppu.peek_vram(&nes.bus.mapper, addr);
    std::array::from_fn(|i| {
        let addr = i as u16 * 0x400;
        u16::from_le_bytes([peek(addr), peek(addr + 1)])
    })
}

/// Set the CHR register of window `w` (0-7): the low 4 bits, then the high ones.
fn chr_register(nes: &mut Nes, h: Header, w: usize, value: u16) {
    let base = 0xB000 + (w as u16 / 2) * 0x1000 + (w as u16 & 1) * 2;
    write(nes, reg(h, base), value as u8 & 0x0F);
    write(nes, reg(h, base + 1), (value >> 4) as u8);
}

/// Read `addr` with `open_bus` left on the data bus.
fn read_with_bus(nes: &mut Nes, addr: u16, open_bus: u8) -> u8 {
    nes.bus.open_bus = open_bus;
    nes.bus.read_access(addr)
}

// ---------------------------------------------------------------------- banking

#[test]
fn prg_banks_and_swap_mode() {
    for h in ALL {
        let mut nes = console(h);
        assert_eq!(prg_windows(&nes), [0, 0, 30, 31], "{h:?}: power-on");
        write(&mut nes, reg(h, 0x8000), 5);
        write(&mut nes, reg(h, 0xA003), 9);
        assert_eq!(prg_windows(&nes), [5, 9, 30, 31], "{h:?}");
        // Five bits; each register answers to all four selects.
        write(&mut nes, reg(h, 0x8002), 0xE7);
        assert_eq!(prg_windows(&nes), [7, 9, 30, 31], "{h:?}");
        // The VRC4's swap mode trades $8000 and $C000; on the VRC2, $9002 is the mirroring.
        write(&mut nes, reg(h, 0x9002), 0x02);
        let swapped = if h.vrc2() { [7, 9, 30, 31] } else { [30, 9, 7, 31] };
        assert_eq!(prg_windows(&nes), swapped, "{h:?}: swap mode");
        write(&mut nes, reg(h, 0x8001), 3);
        let swapped = if h.vrc2() { [3, 9, 30, 31] } else { [30, 9, 3, 31] };
        assert_eq!(prg_windows(&nes), swapped, "{h:?}: swap mode");
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Vertical, "{h:?}");
    }
    // Smaller ROMs wrap the bank numbers and fix their own last two banks.
    let small = Header::new(25, 1, 0);
    let prg: Vec<u8> = (0..8).flat_map(|b| std::iter::repeat_n(b as u8, 0x2000)).collect();
    let mut nes = Nes::new(&Cartridge::from_bytes(&image(small, &prg)).unwrap()).unwrap();
    write(&mut nes, 0x8000, 9);
    assert_eq!(prg_windows(&nes), [1, 0, 6, 7]);
}

#[test]
fn chr_registers_take_their_halves() {
    for h in ALL {
        let mut nes = console(h);
        let shift = h.chr_shift();
        let regs: [u16; 8] = std::array::from_fn(|w| (0x1A5 + w as u16 * 37) % (1 << h.chr_register_bits()));
        for (w, &r) in regs.iter().enumerate() {
            chr_register(&mut nes, h, w, r);
        }
        assert_eq!(chr_windows(&nes), regs.map(|r| r >> shift), "{h:?}");
        assert_eq!(board(&nes).state().chr_registers, regs, "{h:?}");
        // The halves change alone.
        write(&mut nes, reg(h, 0xC002), 0xF6);
        write(&mut nes, reg(h, 0xE001), 0x03);
        let mut expected = regs;
        expected[3] = regs[3] & !0x0F | 6;
        expected[6] = regs[6] & 0x0F | 0x30;
        assert_eq!(chr_windows(&nes), expected.map(|r| r >> shift), "{h:?}");
        // The high half: 5 bits on the VRC4 (512 KiB), 4 on the VRC2.
        write(&mut nes, reg(h, 0xB001), 0xFF);
        let top = if h.vrc2() { 0xF0 } else { 0x1F0 };
        assert_eq!(chr_windows(&nes)[0], (top | regs[0] & 0x0F) >> shift, "{h:?}");
    }
    // On the VRC2a, registers that differ in bit 0 show the same bank.
    let mut nes = console(VRC2A);
    chr_register(&mut nes, VRC2A, 0, 0xEA);
    chr_register(&mut nes, VRC2A, 1, 0xEB);
    assert_eq!(chr_windows(&nes)[..2], [0x75, 0x75]);
    assert_eq!([0, 1].map(|w| board(&nes).chr_bank(w)), [0x75, 0x75]);
}

#[test]
fn chr_ram_is_banked_too() {
    let h = Header { chr_ram: true, ..VRC4D };
    let mut nes = console(h);
    for w in 0..8 {
        chr_register(&mut nes, h, w, 7 - w as u16);
    }
    // 8 KiB: the bank numbers wrap at 8.
    chr_register(&mut nes, h, 7, 0x1F8);
    for w in 0..8u16 {
        nes.bus.mapper.ppu_write(w * 0x400 + 1, 0xA0 + w as u8);
    }
    let page = |n: usize| nes.bus.mapper.chr_peek(n * 0x400 + 1);
    assert_eq!([page(7), page(6), page(1), page(0)], [0xA0, 0xA1, 0xA6, 0xA7]);
}

#[test]
fn each_board_takes_its_own_address_lines() {
    for h in ALL {
        let (a0, a1) = h.lines();
        // The other lines do not select registers: $B000 with any of them set is still $B000.
        for line in (0..8).filter(|&l| l != a0 && l != a1) {
            let mut nes = console(h);
            write(&mut nes, 0xB000 | 1 << line, 0x05);
            let shift = h.chr_shift();
            assert_eq!(chr_windows(&nes)[..2], [5 >> shift, 1 >> shift], "{h:?}: A{line}");
        }
    }
    // Without a submapper, the board takes either row: here the lower row's $B001 and the
    // higher row's $B002.
    for mapper in [21, 23, 25] {
        let lower = Header::new(mapper, 1, 0);
        let higher = Header::new(mapper, 2, 0);
        let mut nes = console(Header::new(mapper, 0, 0));
        write(&mut nes, reg(lower, 0xB001), 0x12);
        write(&mut nes, reg(higher, 0xB002), 0x03);
        write(&mut nes, reg(higher, 0xB003), 0x01);
        assert_eq!(chr_windows(&nes)[..2], [0x120, 0x13], "mapper {mapper}");
        assert_eq!(nes.bus.mapper.name(), "VRC2/VRC4");
    }
}

#[test]
fn mirroring() {
    let expected =
        [Mirroring::Vertical, Mirroring::Horizontal, Mirroring::SingleScreenLow, Mirroring::SingleScreenHigh];
    for h in VRC4S {
        let mut nes = console(h);
        for (v, m) in expected.into_iter().enumerate() {
            write(&mut nes, reg(h, 0x9000), 0xFC | v as u8);
            assert_eq!(nes.bus.mapper.mirroring(), m, "{h:?}");
        }
        // Only $9000 sets it.
        write(&mut nes, reg(h, 0x9001), 0x00);
        write(&mut nes, reg(h, 0x9003), 0x00);
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::SingleScreenHigh, "{h:?}");
    }
    // The VRC2 has it at $9000-$9003, and ignores bit 1: Wai Wai World's $FF is horizontal.
    for h in VRC2S {
        let mut nes = console(h);
        for (r, v, m) in [(0x9000, 0xFF, Mirroring::Horizontal), (0x9001, 0x02, Mirroring::Vertical)] {
            write(&mut nes, reg(h, r), v);
            assert_eq!(nes.bus.mapper.mirroring(), m, "{h:?}: ${r:04X} = ${v:02X}");
        }
        write(&mut nes, reg(h, 0x9003), 0x01);
        assert_eq!(nes.bus.mapper.mirroring(), Mirroring::Horizontal, "{h:?}");
    }
    // Writes to $2000 land in CIRAM where the mirroring says.
    let mut nes = console(VRC4B);
    write(&mut nes, 0x9000, 0x01);
    nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x2005, 0x77);
    assert_eq!(nes.bus.ppu.peek_vram(&nes.bus.mapper, 0x2405), 0x77, "horizontal");
}

// ---------------------------------------------------------------------- $6000-$7FFF

#[test]
fn vrc4_prg_ram_follows_9002_bit_0() {
    for h in [VRC4E, VRC4B, VRC4C] {
        let mut nes = console(h);
        write(&mut nes, 0x6000, 0x5A);
        assert_eq!(read_with_bus(&mut nes, 0x6000, 0x60), 0x60, "{h:?}: disabled at power-on");
        write(&mut nes, reg(h, 0x9002), 0x01);
        write(&mut nes, 0x6000, 0x5A);
        write(&mut nes, 0x6FFF, 0xA5);
        if h.prg_ram == 0x800 {
            // The chip decodes $6000-$6FFF, which the 2 KiB fill twice; $7000-$7FFF is open bus.
            assert_eq!([nes.bus.read_access(0x6800), nes.bus.read_access(0x67FF)], [0x5A, 0xA5], "{h:?}");
            write(&mut nes, 0x7000, 0x11);
            assert_eq!(read_with_bus(&mut nes, 0x7000, 0x70), 0x70, "{h:?}");
            assert_eq!(nes.bus.read_access(0x6000), 0x5A, "{h:?}");
        } else {
            // Ganbare Goemon Gaiden 2's board decodes $7000-$7FFF too.
            write(&mut nes, 0x7FFF, 0x3C);
            let reads = [0x6000, 0x6FFF, 0x7FFF].map(|a| nes.bus.read_access(a));
            assert_eq!(reads, [0x5A, 0xA5, 0x3C], "{h:?}");
            assert_eq!(nes.battery_ram()[0x1FFF], 0x3C);
        }
        // Disabled again (swap mode alone): reads are open bus, writes are lost, the contents
        // stay.
        write(&mut nes, reg(h, 0x9002), 0x02);
        write(&mut nes, 0x6000, 0x11);
        assert_eq!(read_with_bus(&mut nes, 0x6000, 0x60), 0x60, "{h:?}");
        assert_eq!(nes.bus.arena.peek(0x6000), Some(0x5A), "{h:?}");
        write(&mut nes, reg(h, 0x9002), 0x03);
        assert_eq!(nes.bus.read_access(0x6000), 0x5A, "{h:?}");
    }
}

#[test]
fn vrc2_prg_ram_is_always_on() {
    let h = VRC2C;
    let mut nes = console(h);
    write(&mut nes, 0x6000, 0x5A);
    write(&mut nes, 0x7FFF, 0xA5);
    write(&mut nes, reg(h, 0x9002), 0x00);
    assert_eq!([nes.bus.read_access(0x6000), nes.bus.read_access(0x7FFF)], [0x5A, 0xA5]);
    // The battery keeps it.
    let data = nes.battery_ram();
    assert_eq!((data.len(), data[0], data[0x1FFF]), (0x2000, 0x5A, 0xA5));
    // So does an image that does not say which chip it has.
    let mut nes = console(Header { submapper: 0, ..VRC2C });
    write(&mut nes, 0x7FFF, 0xA5);
    assert_eq!(nes.bus.read_access(0x7FFF), 0xA5);
    // A known VRC4 without PRG-RAM has open bus (Teenage Mutant Ninja Turtles).
    let mut nes = console(VRC4D);
    write(&mut nes, 0x9004, 0x01);
    write(&mut nes, 0x6000, 0x01);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x60), 0x60);
    assert!(nes.battery_ram().is_empty());
}

#[test]
fn vrc2_latch_reads_back_bit_0() {
    // Contra's board, and any image without PRG-RAM that does not say which chip it has.
    for h in [VRC2B, Header::new(23, 0, 0), Header::new(21, 0, 0)] {
        let mut nes = console(h);
        assert_eq!(board(&nes).serial_input(), SerialInput::Latch, "{h:?}");
        assert_eq!(read_with_bus(&mut nes, 0x6000, 0x60), 0x60, "{h:?}: power-on");
        write(&mut nes, 0x6FFF, 0xFF);
        // Bit 0 from the latch, the others open bus, anywhere in $6000-$6FFF.
        assert_eq!(read_with_bus(&mut nes, 0x6000, 0x60), 0x61, "{h:?}");
        assert_eq!(read_with_bus(&mut nes, 0x6123, 0x60), 0x61, "{h:?}");
        assert_eq!(nes.bus.peek(0x6800), nes.bus.open_bus | 1, "{h:?}: peek");
        assert_eq!(read_with_bus(&mut nes, 0x7000, 0x70), 0x70, "{h:?}: $7000 is open bus");
        write(&mut nes, 0x7000, 0x00);
        assert_eq!(read_with_bus(&mut nes, 0x6000, 0x60), 0x61, "{h:?}: $7000 does not write it");
        write(&mut nes, 0x6000, 0xFE);
        assert_eq!(read_with_bus(&mut nes, 0x6000, 0xFF), 0xFE, "{h:?}");
        assert!(nes.battery_ram().is_empty());
    }
    assert_eq!(board(&console(VRC4A)).serial_input(), SerialInput::None);
    assert_eq!(board(&console(VRC2C)).serial_input(), SerialInput::None);
}

#[test]
fn vrc2a_grounds_the_serial_input() {
    // TwinBee 3's board: bit 0 reads 0 at $6000-$6FFF, whatever was written there.
    let mut nes = console(VRC2A);
    assert_eq!(board(&nes).serial_input(), SerialInput::Ground);
    write(&mut nes, 0x6000, 0x01);
    assert_eq!(read_with_bus(&mut nes, 0x6000, 0x61), 0x60);
    assert_eq!(read_with_bus(&mut nes, 0x6FFF, 0xFF), 0xFE);
    assert_eq!(nes.bus.peek(0x6800), nes.bus.open_bus & 0xFE, "peek");
    assert_eq!(read_with_bus(&mut nes, 0x7000, 0x71), 0x71, "$7000 is open bus");
    assert_eq!(board(&nes).state().latch, 0);
    assert!(nes.battery_ram().is_empty());
}

// ---------------------------------------------------------------------- headers

#[test]
fn headers() {
    let make = |h: Header, prg_banks: usize| Cartridge::from_bytes(&image(h, &vec![0; prg_banks * 0x2000])).unwrap();
    let names = ["VRC4a", "VRC4c", "VRC2a", "VRC4f", "VRC4e", "VRC2b", "VRC4b", "VRC4d", "VRC2c"];
    for (h, name) in ALL.into_iter().zip(names) {
        let m = Mapper::new(&make(h, 4)).unwrap();
        assert_eq!((m.number(), m.name()), (h.mapper, name));
        assert_eq!(m.counts_cpu_cycles(), !h.vrc2(), "{name}");
    }
    for banks in [2usize, 8, 32] {
        assert!(Mapper::new(&make(VRC4A, banks)).is_ok(), "{} KiB", banks * 8);
    }
    for banks in [6usize, 64] {
        let err = Mapper::new(&make(VRC4A, banks)).unwrap_err();
        assert!(err.to_string().contains("VRC2/VRC4 PRG-ROM"), "{} KiB: {err}", banks * 8);
    }
    let err = Mapper::new(&make(Header::new(25, 5, 0), 4)).unwrap_err();
    assert!(err.to_string().contains("submapper"), "{err}");
    // Mapper 22 is the VRC2a alone.
    let err = Mapper::new(&make(Header::new(22, 3, 0), 4)).unwrap_err();
    assert!(err.to_string().contains("VRC2a submapper"), "{err}");
    // 512 KiB of CHR-ROM is too much for the VRC2.
    let mut img = image(VRC4A, &vec![0; 0x8000]);
    img[8] = 3 << 4;
    let err = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("CHR"), "{err}");
    // 256 KiB is too much for the VRC2a, which halves the bank numbers.
    let mut img = image(VRC2B, &vec![0; 0x8000]);
    img[6] = 0x60;
    img[8] = 0;
    let err = Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap_err();
    assert!(err.to_string().contains("CHR"), "{err}");
    img[5] = 0x10;
    assert_eq!(Mapper::new(&Cartridge::from_bytes(&img[..16 + 0x8000 + 0x20000]).unwrap()).unwrap().number(), 22);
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
    for h in VRC4S {
        let mut nes = console(h);
        nes.bus.end_cycle();
        // The latch in halves.
        write(&mut nes, reg(h, 0xF000), 0xA5);
        write(&mut nes, reg(h, 0xF001), 0x3F);
        assert_eq!(board(&nes).state().irq.latch, 0xF5, "{h:?}");
        write(&mut nes, reg(h, 0xF000), 0x00);
        assert_eq!(board(&nes).state().irq.latch, 0xF0, "{h:?}");
        // Cycle mode, enabled; the acknowledgement stops it (A clear).
        write(&mut nes, reg(h, 0xF002), 0x06);
        assert_eq!(cycles_until_irq(&mut nes, 100), Some(17), "{h:?}");
        write(&mut nes, reg(h, 0xF003), 0x00);
        assert!(!nes.bus.mapper.irq_line());
        assert_eq!(cycles_until_irq(&mut nes, 1000), None, "{h:?}");
        // Scanline mode: 256 - $F0 lines of 113 2/3 cycles.
        write(&mut nes, reg(h, 0xF002), 0x03);
        assert_eq!(cycles_until_irq(&mut nes, 3000), Some((16 * 341u64).div_ceil(3) + 1), "{h:?}");
    }
    // The VRC2 has no IRQ.
    for h in VRC2S {
        let mut nes = console(h);
        write(&mut nes, reg(h, 0xF000), 0x0F);
        write(&mut nes, reg(h, 0xF001), 0x0F);
        write(&mut nes, reg(h, 0xF002), 0x06);
        assert_eq!(nes.bus.mapper.cpu_irq_cycle(), None, "{h:?}");
        assert_eq!(cycles_until_irq(&mut nes, 1000), None, "{h:?}");
        assert_eq!(board(&nes).state().irq.latch, 0, "{h:?}");
    }
}

/// A program whose IRQ handler counts IRQs at $11, acknowledges them and switches the CHR bank
/// of $0000 and the PRG bank at $8000, while the main loop reads the PRG bank and writes
/// PRG-RAM. The IRQ counter runs with `latch` and `control`.
fn irq_program(h: Header, latch: u8, control: u8) -> Cartridge {
    let [r9002_lo, r9002_hi] = reg(h, 0x9002).to_le_bytes();
    let [f000_lo, f000_hi] = reg(h, 0xF000).to_le_bytes();
    let [f001_lo, f001_hi] = reg(h, 0xF001).to_le_bytes();
    let [f002_lo, f002_hi] = reg(h, 0xF002).to_le_bytes();
    let [f003_lo, f003_hi] = reg(h, 0xF003).to_le_bytes();
    let [b001_lo, b001_hi] = reg(h, 0xB001).to_le_bytes();
    #[rustfmt::skip]
    let mut code = vec![
        0x78, 0xA2, 0xFF, 0x9A,           // SEI LDX #$FF TXS
        0xA9, 0x40, 0x8D, 0x17, 0x40,     // LDA #$40 STA $4017     ; no frame IRQ
        0xA9, 0x01, 0x8D, r9002_lo, r9002_hi, // LDA #1 STA $9002   ; PRG-RAM on
        0xA9, latch, 0x8D, f000_lo, f000_hi, // LDA #latch STA $F000 ; low half
        0x4A, 0x4A, 0x4A, 0x4A,           // LSR LSR LSR LSR
        0x8D, f001_lo, f001_hi,           // STA $F001              ; high half
        0xA9, control, 0x8D, f002_lo, f002_hi, // LDA #control STA $F002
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
        0x8D, f003_lo, f003_hi,           // STA $F003
        0xA5, 0x11, 0x8D, 0x00, 0xB0,     // LDA $11 STA $B000
        0x8D, b001_lo, b001_hi,           // STA $B001
        0x29, 0x1F, 0x8D, 0x00, 0x80,     // AND #$1F STA $8000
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
    let MapperSnapshot::Vrc4 { mut state, .. } = nes.bus.mapper.snapshot() else { panic!() };
    state.irq = state.irq.at(nes.cycles());
    state.irq.synced = 0;
    format!("{state:?}")
}

#[test]
fn lazy_counter_matches_one_clocked_every_cycle() {
    // Every 32 lines, every 256 cycles, and an IRQ storm.
    for (latch, control) in [(0xE0u8, 0x03u8), (0x00, 0x07), (0xFC, 0x07)] {
        for h in [VRC4C, VRC4E, VRC4B] {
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
            // The program ran, took IRQs and wrote PRG-RAM.
            let (loops, irqs) = (lazy.bus.peek(0x10), lazy.bus.peek(0x11));
            assert!(irqs != 0 && loops != 0, "{what}: {loops} loops, {irqs} IRQs");
            assert!(lazy.bus.peek(0x6010).abs_diff(loops) <= 1, "{what}: PRG-RAM");
        }
    }
}

#[test]
fn save_state_keeps_the_counter_the_banks_and_the_latch() {
    let cart = irq_program(VRC4E, 0xF9, 0x03);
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
    assert_eq!(prg_windows(&nes)[..3], [0, 0, 30]);
    assert_eq!(board(&nes).state().prg_mode, 0);
    assert!(!board(&nes).state().irq.enabled);

    let mut nes = console(VRC2B);
    write(&mut nes, 0x6000, 0x01);
    write(&mut nes, 0x9000, 0x01);
    let state = nes.save_state();
    let mut loaded = console(VRC2B);
    loaded.load_state(&state).unwrap();
    assert_eq!(board(&loaded).state().latch, 1);
    assert_eq!(loaded.bus.mapper.mirroring(), Mirroring::Horizontal);
    assert_eq!(read_with_bus(&mut loaded, 0x6000, 0x60), 0x61);
}
