//! Save states: a console loaded from one goes on as the one that saved it.

mod common;

use common::native;
use oksfc_core::Snes;
use oksfc_core::dsp::{EchoReads, EndxWrites, MainOut, PeriodReads, VoiceReads};
use oksfc_core::scope::SuperScope;

/// DIR, the S-DSP's register of the sample directory's page.
const DIR: usize = 0x5D;
use oksfc_core::savestate::{SaveStateError, VERSION};

/// Turns the picture on, and loops writing a counter to CGRAM and to the S-SMP's port 0; the
/// NMI handler counts frames. The S-DSP plays noise on voice 0 at full volume.
fn console() -> Snes {
    let mut snes = native(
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
    );
    // VOLL, VOLR, ADSR1 (attack at once), ADSR2 (sustain at the top), MVOLL, MVOLR, NON, FLG
    // (echo writes off, the fastest noise) and KON.
    let dsp = &mut snes.bus.apu.mem.dsp;
    for (reg, value) in [
        (0x00, 0x7F),
        (0x01, 0x7F),
        (0x05, 0x8F),
        (0x06, 0xE0),
        (0x0C, 0x7F),
        (0x1C, 0x7F),
        (0x3D, 0x01),
        (0x6C, 0x3F),
        (0x4C, 0x01),
    ] {
        dsp.write(reg, value);
    }
    snes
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
    // In the middle of a frame, where the S-SMP reads ENDX in the cycles before a sample in which
    // voice 0 writes it, which the read makes ahead.
    for _ in 0..1234 {
        snes.step();
    }
    let mut cycles = 0;
    while !(1..=2).contains(&cycles) {
        snes.step();
        snes.bus.apu.settle();
        cycles = 32 - snes.bus.apu.mem.cycles % 32;
    }
    let mem = &mut snes.bus.apu.mem;
    mem.dsp.read_before_sample(0x7C, cycles, &mut mem.ram);
    assert!(mem.dsp.endx != EndxWrites::default(), "the S-DSP has made a write of ENDX ahead");
    // PMON, written after the S-DSP has read it for the next sample.
    mem.dsp.write_before_sample(0x2D, 0xFE, cycles, &mut mem.ram);
    assert!(mem.dsp.period != PeriodReads::default(), "the S-DSP keeps what it read of PMON");
    // FIR0, written after the S-DSP has read it for the echo of the last sample.
    mem.dsp.write_before_sample(0x0F, 0x40, cycles, &mut mem.ram);
    assert!(mem.dsp.echo_reads != EchoReads::default(), "the S-DSP keeps what it read of FIR0");
    // DIR, written as it is after the S-DSP has read it for the next sample.
    let latch = mem.dsp.dir_latch;
    mem.dsp.write_before_sample(DIR as u8, mem.dsp.regs[DIR], cycles, &mut mem.ram);
    assert!(mem.dsp.dir_latch != latch, "the S-DSP keeps what it read of DIR");
    assert!(mem.dsp.main != MainOut::default(), "the S-DSP has a main output to send out");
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

/// In the middle of a frame, the S-DSP may be behind the rest of the S-SMP, as no state has it.
#[test]
fn a_state_saved_while_the_s_dsp_is_behind_goes_on_as_the_console_that_saved_it() {
    let mut snes = console();
    snes.run_frame();
    let behind = |snes: &Snes| snes.bus.apu.cycles() - snes.bus.apu.mem.cycles;
    for _ in 0..1000 {
        if behind(&snes) < 200 {
            snes.step();
        }
    }
    assert!(behind(&snes) >= 200, "the S-DSP is {} cycles behind", behind(&snes));
    let state = snes.save_state();
    let mut other = console();
    other.load_state(&state).unwrap();
    assert_eq!((behind(&other), other.bus.apu.cycles()), (0, snes.bus.apu.cycles()));
    assert!(other.save_state() == state, "the state loads as it was saved");
    assert!(run(&mut other) == run(&mut snes), "they differ after five frames");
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
fn states_of_versions_8_to_22_load_as_they_were_saved() {
    let mut snes = console();
    for _ in 0..3 {
        snes.run_frame();
    }
    snes.bus.apu.mem.dsp.echo_out = [None; 2];
    // PMON, FIR0 and DIR, written after the S-DSP has read them, which it keeps.
    let mem = &mut snes.bus.apu.mem;
    for (reg, value) in [(0x2D, 0xFE), (0x0F, 0x40), (DIR as u8, 0x12)] {
        mem.dsp.write_before_sample(reg, value, 1, &mut mem.ram);
    }
    // The S-DSP's reads due, which a save makes.
    snes.bus.apu.mem.read_brr_due();
    let state = snes.save_state();
    // Without a coprocessor, what versions 9 and 11 to 23 added comes last: the two empty halves
    // of an echo write, the S-DSP's BRR reads, ENVX and OUTX as the S-SMP accesses them, the loop
    // addresses that the voices have read, their registers as they read them, the steps that a
    // write may have them make again, their reads of VOLL and VOLR, the main output of the last
    // sample, the writes of ENDX of voices 0 and 1, PMON, NON, EON and FLG as the S-DSP has read
    // them for the next sample, what the echo's filter and feedback take besides the entry, DIR as
    // the S-DSP has read it for the voices, then the Super Scope in port 2, none.
    let dsp = &snes.bus.apu.mem.dsp;
    let mut rest = state.as_slice();
    let mut take = |record: Vec<u8>| {
        let (before, bytes) = rest.split_at(rest.len() - record.len());
        assert_eq!(bytes, record);
        rest = before;
        before
    };
    let version_22 = take(postcard::to_allocvec(&None::<SuperScope>).unwrap());
    let version_21 = take(postcard::to_allocvec(&Some(dsp.dir_latch)).unwrap());
    let version_20 = take(postcard::to_allocvec(&Some(dsp.echo_reads)).unwrap());
    let version_19 = take(postcard::to_allocvec(&Some(dsp.period)).unwrap());
    let version_18 = take(postcard::to_allocvec(&Some(dsp.endx)).unwrap());
    let version_17 = take(postcard::to_allocvec(&Some(dsp.main)).unwrap());
    take(postcard::to_allocvec(&Some(dsp.volumes)).unwrap());
    let steps = postcard::to_allocvec(&Some(dsp.steps)).unwrap();
    take(steps.clone());
    let before_16 = take(postcard::to_allocvec(&Some(dsp.reads)).unwrap());
    let before_13 = take(postcard::to_allocvec(&Some(dsp.dir)).unwrap());
    let before_12 = take(postcard::to_allocvec(&Some(dsp.readouts)).unwrap());
    let before_11 = take(postcard::to_allocvec(&Some(dsp.brr)).unwrap());
    let before_9 = take(vec![0, 0]);
    // Versions 13 and 14 keep SRCN alone as the voices read it, after ENVX and OUTX, and
    // version 14 the loop addresses after it.
    let srcn = ([1; 8], [2; 8], [0x0F, 0xF0]);
    let before_14 = [before_13, &postcard::to_allocvec(&Some(srcn)).unwrap()].concat();
    let before_15 = [&before_14, &postcard::to_allocvec(&Some(dsp.dir)).unwrap()[..]].concat();
    // Version 15 keeps the registers but FLG as the voices read them in their place, then the
    // steps.
    let voices = ([[3; 8]; 8], [[4; 8]; 8], [0x3C, 0xC3]);
    let version_15 = [before_16, &postcard::to_allocvec(&Some(voices)).unwrap(), &steps].concat();
    // Version 16 keeps the registers as the voices read them.
    let reads = VoiceReads::of_voices(([[5; 8]; 8], [[6; 8]; 8], [0x5A, 0xA5]));
    let version_16 = [before_16, &postcard::to_allocvec(&Some(reads)).unwrap(), &steps].concat();
    let (brr, readouts, dir, regs, dsp_reads, dsp_steps, volumes, main, endx, period, echo_reads, dir_latch) = (
        dsp.brr,
        dsp.readouts,
        dsp.dir,
        dsp.regs,
        dsp.reads,
        dsp.steps,
        dsp.volumes,
        dsp.main,
        dsp.endx,
        dsp.period,
        dsp.echo_reads,
        dsp.dir_latch,
    );
    let olds = [
        (8u32, before_9),
        (9, before_11),
        (10, before_11),
        (11, before_12),
        (12, before_13),
        (13, &before_14),
        (14, &before_15),
        (15, &version_15),
        (16, &version_16),
        (17, version_17),
        (18, version_18),
        (19, version_19),
        (20, version_20),
        (21, version_21),
        (22, version_22),
    ];
    for (version, old) in olds {
        // As the state with a controller in port 2, before version 22 with DIR as it is, before
        // version 21 with EVOLL and EVOLR for the echo as
        // they are too, before version 20 with nothing of PMON, NON, EON and FLG kept as the S-DSP
        // read them, before version 19 with no write of ENDX made ahead of its sample, before
        // version 18 with a silent main output for the last sample, before version 17 with nothing
        // of the mix to make again and VOLL and VOLR as they are when the voices need them, before
        // version 16 with FLG too, before version 15 with the registers but SRCN and no steps to
        // make again, before version 14 with the sample directory too, before version 13 SRCN,
        // before version 12 with ENVX and OUTX as the samples wrote them, before version 11 with
        // the BRR reads made with the samples, and before version 10 its rings of decoded samples
        // taken as rings of 16.
        let mut expected = console();
        expected.load_state(&state).unwrap();
        let dsp = &mut expected.bus.apu.mem.dsp;
        dsp.loaded(
            [None; 2],
            (version >= 11).then_some(brr),
            (version >= 12).then_some(readouts),
            (version >= 14).then_some(dir),
            match version {
                17.. => Some(dsp_reads),
                16 => Some(reads),
                15 => Some(VoiceReads::of_voices(voices)),
                13 | 14 => Some(VoiceReads::of_srcn(&regs, srcn)),
                _ => None,
            },
            (version >= 15).then_some(dsp_steps),
            (version >= 17).then_some(volumes),
            (version >= 18).then_some(main),
            (version >= 19).then_some(endx),
            (version >= 20).then_some(period),
            (version >= 21).then_some(echo_reads),
            (version >= 22).then_some(dir_latch),
            version < 10,
        );
        let mut old = old.to_vec();
        old[8..12].copy_from_slice(&version.to_le_bytes());
        let mut other = console();
        other.load_state(&old).unwrap_or_else(|e| panic!("version {version}: {e}"));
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
