//! Save states: a console loaded from one goes on as the one that saved it.

mod common;

use common::native;
use oksfc_core::Snes;
use oksfc_core::savestate::{SaveStateError, VERSION};

/// Turns the picture on, and loops writing a counter to CGRAM and to the S-SMP's port 0; the
/// NMI handler counts frames.
fn console() -> Snes {
    native(
        &[
            0xA9, 0x0F, // LDA #$0F
            0x8D, 0x00, 0x21, // STA $2100
            0xA9, 0x81, // LDA #$81
            0x8D, 0x00, 0x42, // STA $4200
            0xE6, 0x10, // INC $10
            0xA5, 0x10, // LDA $10
            0x8D, 0x22, 0x21, // STA $2122
            0x8D, 0x40, 0x21, // STA $2140
            0x80, 0xF4, // BRA -12
        ],
        &[
            0xEE, 0x00, 0x00, // INC $0000
            0xAD, 0x10, 0x42, // LDA $4210
            0x40, // RTI
        ],
        &[],
    )
}

/// Five frames with B held: the state and the picture after them.
fn run(snes: &mut Snes) -> (Vec<u8>, Vec<u16>) {
    for _ in 0..5 {
        snes.set_pads([0x8000, 0]);
        snes.run_frame();
    }
    (snes.save_state(), snes.bus.ppu.frame.to_vec())
}

#[test]
fn a_loaded_state_goes_on_as_the_console_that_saved_it() {
    let mut snes = console();
    for _ in 0..3 {
        snes.run_frame();
    }
    // In the middle of a frame.
    for _ in 0..1234 {
        snes.step();
    }
    let state = snes.save_state();
    assert_eq!(state[8..12], VERSION.to_le_bytes());
    let (after, picture) = run(&mut snes);
    assert!(picture.iter().any(|&p| p != 0), "the picture is not black");

    let mut other = console();
    other.load_state(&state).unwrap();
    assert!(other.save_state() == state, "the state loads as it was saved");
    let (other_after, other_picture) = run(&mut other);
    assert!(other_after == after, "the states differ after five frames");
    assert!(other_picture == picture, "the pictures differ after five frames");
}

#[test]
fn states_of_other_roms_and_damaged_ones_do_not_load() {
    let state = console().save_state();
    let mut other_rom = native(&[0xEA], &[], &[]);
    assert!(matches!(other_rom.load_state(&state), Err(SaveStateError::RomMismatch)));
    let mut snes = console();
    assert!(matches!(snes.load_state(b"OKFCSAVE\x01\0\0\0"), Err(SaveStateError::BadMagic)));
    let mut later = state.clone();
    later[8] = 99;
    assert!(matches!(snes.load_state(&later), Err(SaveStateError::Version { found: 99, .. })));
    let e = snes.load_state(&state[..state.len() / 2]).unwrap_err();
    assert!(e.to_string().contains("saved by a build whose state has other fields"), "{e}");
    // Printers of the error chain end with its last error: this one, not postcard's.
    assert!(std::error::Error::source(&e).is_none());
}

#[test]
fn states_of_versions_8_to_13_load_as_they_were_saved() {
    let mut snes = console();
    for _ in 0..3 {
        snes.run_frame();
    }
    snes.bus.apu.mem.dsp.echo_out = [None; 2];
    // The S-DSP's reads due, which a save makes.
    snes.bus.apu.mem.read_brr_due();
    let state = snes.save_state();
    // Without a coprocessor, what versions 9, 11, 12, 13 and 14 added comes last: the two empty
    // halves of an echo write, the S-DSP's BRR reads, ENVX and OUTX as the S-SMP accesses them,
    // SRCN as the voices read it, then the loop addresses that they have read.
    let dsp = &snes.bus.apu.mem.dsp;
    let dir = postcard::to_allocvec(&Some(dsp.dir)).unwrap();
    let (before_14, dir_bytes) = state.split_at(state.len() - dir.len());
    assert_eq!(dir_bytes, dir);
    let srcn = postcard::to_allocvec(&Some(dsp.srcn)).unwrap();
    let (before_13, srcn_bytes) = before_14.split_at(before_14.len() - srcn.len());
    assert_eq!(srcn_bytes, srcn);
    let readouts = postcard::to_allocvec(&Some(dsp.readouts)).unwrap();
    let (before_12, readout_bytes) = before_13.split_at(before_13.len() - readouts.len());
    assert_eq!(readout_bytes, readouts);
    let brr = postcard::to_allocvec(&Some(dsp.brr)).unwrap();
    let (before_11, brr_bytes) = before_12.split_at(before_12.len() - brr.len());
    assert_eq!(brr_bytes, brr);
    let (before_9, echo) = before_11.split_at(before_11.len() - 2);
    assert_eq!(echo, [0, 0]);
    let (brr, readouts, srcn) = (dsp.brr, dsp.readouts, dsp.srcn);
    let olds = [(8u32, before_9), (9, before_11), (10, before_11), (11, before_12), (12, before_13), (13, before_14)];
    for (version, old) in olds {
        // As the state with the sample directory as the voices read it when they need it, before
        // version 13 with SRCN too, before version 12 with ENVX and OUTX as the samples wrote
        // them, before version 11 with the BRR reads made with the samples, and before version
        // 10 its rings of decoded samples taken as rings of 16.
        let mut expected = console();
        expected.load_state(&state).unwrap();
        let dsp = &mut expected.bus.apu.mem.dsp;
        dsp.loaded(
            [None; 2],
            (version >= 11).then_some(brr),
            (version >= 12).then_some(readouts),
            (version == 13).then_some(srcn),
            None,
            version < 10,
        );
        let mut old = old.to_vec();
        old[8..12].copy_from_slice(&version.to_le_bytes());
        let mut other = console();
        other.load_state(&old).unwrap();
        assert!(other.save_state() == expected.save_state(), "version {version}");
    }
}

#[test]
fn a_loaded_state_finds_the_accesses_to_the_echo_entry_it_holds() {
    let mut snes = console();
    // ESA: the echo buffer at $8000, which the next echo write takes.
    snes.bus.apu.mem.dsp.write(0x6D, 0x80);
    snes.run_frame();
    let block = snes.bus.apu.mem.dsp.echo_block;
    assert_eq!(block & 0xFF00, 0x8000);
    let mut other = console();
    other.load_state(&snes.save_state()).unwrap();
    assert_eq!(other.bus.apu.mem.dsp.echo_block, block);
}
