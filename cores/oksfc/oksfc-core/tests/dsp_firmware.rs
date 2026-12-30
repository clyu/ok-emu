//! The dumps of the DSP-n's firmware on the µPD77C25, driven as the S-CPU drives it: each
//! answers commands as fullsnes ("SNES Cart DSP-n/ST010/ST011 - BIOS Functions") says. The
//! dumps are not in the repository: the tests look for them where ok-emu, run at its root,
//! does besides next to a game, in `bios` there and in `~/.config/ok-emu/bios`, and skip those
//! that are not there.

use std::path::{Path, PathBuf};

use oksfc_core::cart::{DspChip, find_firmware};
use oksfc_core::upd77c25::{Port, Upd77c25};

/// Cycles that the firmware gets for each transfer, more than the commands here take.
const TURN: u64 = 20_000;

/// The µPD77C25 with the firmware of `chip`, if its dump is there.
fn host(chip: DspChip) -> Option<Host> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")));
    let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../bios")];
    dirs.extend(config.map(|dir| dir.join("ok-emu/bios")));
    let firmware = find_firmware(&dirs, chip).unwrap_or_else(|e| panic!("{e}"));
    if firmware.is_none() {
        eprintln!("skipping: no {}.bin in the repository's bios/ or ~/.config/ok-emu/bios", chip.file_stem());
    }
    firmware.map(|firmware| Host(Upd77c25::new(firmware)))
}

/// The S-CPU's side: it waits for RQM in SR, then moves a byte through DR if SR's DRC says
/// DR has 8 bits, else a word, its low byte first.
struct Host(Upd77c25);

impl Host {
    /// Let the firmware run until it waits; whether DR has 16 bits.
    fn wait(&mut self) -> bool {
        let chip = &mut self.0;
        chip.run_until(chip.r.cycles + TURN);
        let status = chip.read(Port::Status);
        assert!(status & 0x80 != 0, "no RQM: the firmware is at ${:03X}", chip.r.pc);
        status & 0x04 == 0
    }

    fn write(&mut self, value: u16) {
        let wide = self.wait();
        self.0.write(Port::Data, value as u8);
        if wide {
            self.0.write(Port::Data, (value >> 8) as u8);
        }
    }

    fn read(&mut self) -> u16 {
        let wide = self.wait();
        let low = self.0.read(Port::Data);
        if wide { u16::from_le_bytes([low, self.0.read(Port::Data)]) } else { u16::from(low) }
    }
}

/// Commands $2F of the DSP-1, the DSP-1B and the DSP-3, which take a word, and $14 of the
/// DSP-4 hand back the version of the firmware; then DR holds what tells that a command is
/// done, $80 or, on the DSP-4, $FFFF.
#[test]
fn each_firmware_tells_its_version() {
    for (chip, command, version, done) in [
        (DspChip::Dsp1, &[0x2F, 0][..], 0x0100, 0x80),
        (DspChip::Dsp1b, &[0x2F, 0], 0x0101, 0x80),
        (DspChip::Dsp3, &[0x2F, 0], 0x0300, 0x80),
        (DspChip::Dsp4, &[0x14], 0x0400, 0xFFFF),
    ] {
        let Some(mut host) = host(chip) else { continue };
        for &word in command {
            host.write(word);
        }
        assert_eq!(host.read(), version, "{chip}");
        assert_eq!(host.read(), done, "{chip}");
    }
}

/// Command $01 of the DSP-2 takes 8 rows of 8 pixels of 4 bits, two pixels a byte with the
/// left one in the high nibble, and hands back the SNES's tile of them: the rows of bit
/// planes 0 and 1, then those of planes 2 and 3.
#[test]
fn the_dsp2_turns_a_bitmap_into_a_tile() {
    let Some(mut host) = host(DspChip::Dsp2) else { return };
    let bitmap: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(0x37).wrapping_add(0x11)).collect();
    host.write(0x01);
    for &byte in &bitmap {
        host.write(byte.into());
    }
    let tile: Vec<u8> = (0..32).map(|_| host.read() as u8).collect();
    let mut expected = [0u8; 32];
    for y in 0..8 {
        for x in 0..8 {
            let pixel = bitmap[y * 4 + x / 2] >> (4 - x % 2 * 4) & 0xF;
            for plane in (0..4).filter(|p| pixel >> p & 1 != 0) {
                expected[plane / 2 * 16 + y * 2 + plane % 2] |= 0x80 >> x;
            }
        }
    }
    assert_eq!(tile, expected);
}
