//! The SPC7110 of three games' boards (fullsnes, "SNES Cart SPC7110"): decompression
//! ([`unpack`], over the stream decoder in [`decomp`]), a read port into the data ROM
//! ([`data_port`]), a multiply/divide unit ([`alu`]), the windows onto the data ROM and the SRAM
//! gate. The board with the clock has an RTC-4513 ([`rtc`]) at $4840-$4842.

mod alu;
mod data_port;
pub mod decomp;
pub mod rtc;
mod unpack;

use serde::{Deserialize, Serialize};

use self::alu::Alu;
use self::data_port::DataPort;
use self::rtc::Rtc4513;
use self::unpack::Unpacker;
use crate::cart::mirror;

/// The program ROM, at the start of the image; the data ROM follows.
pub const PROGRAM_SIZE: usize = 0x10_0000;

/// The data ROM's blocks that the windows show at power-on.
pub const DATA_BANKS: [u8; 3] = [0, 1, 2];

/// $4830 bit 7: the SRAM answers at $6000-$7FFF.
const SRAM_ENABLE: u8 = 0x80;

/// Byte `address` of the data ROM, in the image `rom`, repeated as its chips repeat it.
fn data_rom_byte(rom: &[u8], address: u32) -> u8 {
    let Some(data) = rom.get(PROGRAM_SIZE..).filter(|d| !d.is_empty()) else { return 0 };
    data[mirror(address as usize, data.len())]
}

/// The chip's registers and units. A save state holds it through serde.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spc7110 {
    /// $4831-$4833: the data ROM's blocks in the windows at banks $D0, $E0 and $F0. The bus
    /// reads this after [`Spc7110::write`] returns `true`, and after a state is loaded.
    pub banks: [u8; 3],
    /// The clock at $4840-$4842, on the board that has one. The bus calls it directly for
    /// those registers.
    pub rtc: Option<Rtc4513>,
    unpacker: Unpacker,
    port: DataPort,
    alu: Alu,
    /// $4830.
    sram_control: u8,
    /// $4834, which the check programs set before their SRAM tests. What it selects is unknown:
    /// all three boards have one 8 KiB SRAM, and here it only holds what is written.
    sram_bank: u8,
}

impl Default for Spc7110 {
    fn default() -> Self {
        Self {
            banks: DATA_BANKS,
            rtc: None,
            unpacker: Unpacker::default(),
            port: DataPort::default(),
            alu: Alu::default(),
            sram_control: 0,
            sram_bank: 0,
        }
    }
}

impl Spc7110 {
    /// The chip at power-on, with the clock if the board has one.
    pub fn new(has_rtc: bool) -> Self {
        Self { rtc: has_rtc.then(Rtc4513::default), ..Self::default() }
    }

    /// The reset button. The clock runs on its battery and keeps its state, but the chip's
    /// line to it falls.
    pub fn reset(&mut self) {
        let mut rtc = self.rtc.take();
        if let Some(clock) = &mut rtc {
            clock.deselect();
        }
        *self = Self { rtc, ..Self::default() };
    }

    /// The SRAM at $6000-$7FFF answers; the bus treats it as open bus otherwise.
    pub fn sram_enabled(&self) -> bool {
        self.sram_control & SRAM_ENABLE != 0
    }

    /// Read register `reg` ($4800-$483F; bank $50 reads as $4800), with `rom` the whole image.
    /// `None` is an address the chip does not answer, which reads as open bus.
    pub fn read(&mut self, reg: u16, rom: &[u8]) -> Option<u8> {
        Some(match reg {
            0x4800..=0x480C => self.unpacker.read(reg, rom),
            0x4810..=0x4818 | 0x481A => self.port.read(reg, rom),
            0x4820..=0x482F => self.alu.read(reg),
            0x4830 => self.sram_control,
            0x4831..=0x4833 => self.banks[usize::from(reg - 0x4831)],
            0x4834 => self.sram_bank,
            _ => return None,
        })
    }

    /// Write register `reg` ($4800-$483F), with `rom` the whole image. Returns whether
    /// [`Spc7110::banks`] changed, so that the bus maps ROM anew.
    pub fn write(&mut self, reg: u16, value: u8, rom: &[u8]) -> bool {
        match reg {
            0x4801..=0x480B => self.unpacker.write(reg, value, rom),
            0x4811..=0x4818 => self.port.write(reg, value),
            0x4820..=0x482E => self.alu.write(reg, value),
            0x4830 => self.sram_control = value,
            0x4831..=0x4833 => {
                let bank = &mut self.banks[usize::from(reg - 0x4831)];
                let changed = *bank != value;
                *bank = value;
                return changed;
            }
            0x4834 => self.sram_bank = value,
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Vec<u8> {
        let mut rom = vec![0; PROGRAM_SIZE];
        rom.extend((0..0x2000u32).map(|a| (a + 1) as u8));
        rom
    }

    /// What the check programs' first test compares after power-on (SPL4 $C5:43AD).
    #[test]
    fn the_registers_at_power_on() {
        let rom = image();
        let mut chip = Spc7110::new(false);
        for reg in (0x4800..=0x480C).chain(0x4810..=0x4818).chain([0x481A]).chain(0x4820..=0x482F).chain([0x4834]) {
            assert_eq!(chip.read(reg, &rom), Some(0), "${reg:04X}");
        }
        for (reg, value) in [(0x4830, 0), (0x4831, 0), (0x4832, 1), (0x4833, 2)] {
            assert_eq!(chip.read(reg, &rom), Some(value), "${reg:04X}");
        }
        assert!(!chip.sram_enabled());
    }

    #[test]
    fn addresses_without_a_register_are_open_bus() {
        let rom = image();
        let mut chip = Spc7110::new(false);
        for reg in [0x480D, 0x480F, 0x4819, 0x481B, 0x481F, 0x4835, 0x483F] {
            assert_eq!(chip.read(reg, &rom), None, "${reg:04X}");
        }
    }

    #[test]
    fn a_window_reports_only_a_real_change() {
        let rom = image();
        let mut chip = Spc7110::default();
        assert!(!chip.write(0x4832, 1, &rom));
        assert!(chip.write(0x4832, 5, &rom));
        assert_eq!(chip.banks, [0, 5, 2]);
        assert_eq!(chip.read(0x4832, &rom), Some(5));
    }

    #[test]
    fn the_sram_gate_is_bit_7() {
        let rom = image();
        let mut chip = Spc7110::default();
        chip.write(0x4830, 0x7F, &rom);
        assert!(!chip.sram_enabled());
        chip.write(0x4830, 0x80, &rom);
        assert!(chip.sram_enabled());
    }

    #[test]
    fn the_data_rom_repeats_past_its_end() {
        let rom = image();
        assert_eq!(data_rom_byte(&rom, 0), 1);
        assert_eq!(data_rom_byte(&rom, 0x2000), 1);
        assert_eq!(data_rom_byte(&rom[..PROGRAM_SIZE], 0), 0);
    }

    #[test]
    fn the_reset_button_keeps_the_clock_and_clears_the_rest() {
        let rom = image();
        let mut chip = Spc7110::new(true);
        chip.write(0x4831, 3, &rom);
        chip.write(0x4830, 0x80, &rom);
        let clock = chip.rtc.as_mut().unwrap();
        clock.write(0x4840, 1);
        chip.reset();
        assert_eq!(chip.banks, DATA_BANKS);
        assert!(!chip.sram_enabled());
        assert_eq!(chip.rtc.as_mut().unwrap().read(0x4840), 0);
    }

    #[test]
    fn a_state_survives_serialization() {
        let rom = image();
        let mut chip = Spc7110::new(true);
        chip.write(0x4811, 0x34, &rom);
        chip.write(0x4820, 0x12, &rom);
        let bytes = postcard::to_allocvec(&chip).unwrap();
        assert_eq!(postcard::from_bytes::<Spc7110>(&bytes).unwrap(), chip);
    }
}
