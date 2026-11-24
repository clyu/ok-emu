//! The save-state encoding, pinned.
//!
//! A save state holds the fields of each part of the console in order, without their names
//! (postcard), and [`okfc_core::savestate::VERSION`] does not change with them. A field added
//! to a board's state, or a [`MapperSnapshot`](okfc_core::mapper::MapperSnapshot) variant
//! inserted before others, makes the states saved before and the movies recorded before (a
//! movie starts from a save state) fail to load or load into the wrong fields. This test
//! compares the encoding of power-on states with the one recorded here, so that such a change
//! is made on purpose. It only sees what changes the bytes of those states: two fields of the
//! same type swapped while they hold the same value at power-on go unnoticed.

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::mapper::{Mapper, MapperError};
use serde::Serialize;

/// For every supported mapper number: the length and FNV-1a hash of the postcard encoding of
/// the board's power-on state ([`Mapper::snapshot`]) on [`cart`], and the variant it saves.
const BOARDS: &[(u16, usize, u64)] = &[
    (0, 2, 0x08328807b4eb6fed),      // Nrom
    (1, 8, 0x5ff5653912c2808a),      // Mmc1
    (2, 3, 0xd0a397186727310c),      // Uxrom
    (3, 3, 0xb6a72618586f350b),      // Cnrom
    (4, 20, 0x1ff809801bd60c17),     // Mmc3
    (5, 1104, 0x889b6a8d6aef99fc),   // Mmc5
    (7, 4, 0x4cfad6c24f7bf87d),      // Axrom
    (9, 10, 0x821d00d963e1ab6c),     // Mmc2
    (10, 10, 0x821d00d963e1ab6c),    // Mmc2
    (13, 16390, 0xd9ce271a1406a1a6), // Cprom
    (16, 285, 0x1d62fa9dc2300e3a),   // Bandai
    (18, 20, 0x4217352f84aa9670),    // Ss88006
    (19, 168, 0xdcad9c30af8912e7),   // Namco163
    (21, 24, 0x118293c32ce31052),    // Vrc4
    (22, 24, 0x118293c32ce31052),    // Vrc4
    (23, 24, 0x118293c32ce31052),    // Vrc4
    (24, 44, 0x1711f5917529a52d),    // Vrc6
    (25, 24, 0x118293c32ce31052),    // Vrc4
    (26, 44, 0x1711f5917529a52d),    // Vrc6
    (32, 13, 0xce4137806b9b1d09),    // G101
    (33, 11, 0x700b37b9109f3f92),    // Tc0190
    (34, 5, 0x683a4ade75da8e8c),     // Bnrom
    (37, 21, 0xc984710724cc2d0a),    // Zz
    (47, 21, 0xce3d4fd3413944a9),    // Qj
    (48, 19, 0xb243aeb474de6c1f),    // Tc0690
    (65, 19, 0xe10531303b668e5f),    // H3001
    (66, 4, 0xad002ab9f9463bec),     // Gxrom
    (67, 13, 0x3ea55e6ca3e6fdc3),    // Sunsoft3
    (68, 11, 0xe07d02857069e310),    // Sunsoft4
    (69, 51, 0x9ce6b7f30192bbbe),    // Fme7
    (70, 3, 0x97dda418d7ff1269),     // Bandai74161
    (72, 5, 0xa7a820b2e86a85a4),     // Jf17
    (73, 8, 0x43addb5f5ec6ac6a),     // Vrc3
    (75, 8, 0x987468c2d70edbd5),     // Vrc1
    (76, 11, 0x8ab6aae5f6f6703e),    // Namco108
    (77, 6149, 0x724744ce51c135d2),  // Lrog017
    (78, 3, 0x7537b818c45f17bd),     // Irem74161
    (80, 143, 0x931ecea6e0e79946),   // X1005
    (82, 5138, 0x6bebb60ca27af6bd),  // X1017
    (85, 124, 0xf5bf17fbf3dac36b),   // Vrc7
    (86, 4, 0xad002ab9f9463bec),     // Gxrom
    (87, 3, 0xa0871f18dce71114),     // J87
    (88, 11, 0x8ab6aae5f6f6703e),    // Namco108
    (89, 3, 0xbb743717ca275bac),     // Sunsoft2
    (92, 5, 0xa7a820b2e86a85a4),     // Jf17
    (93, 3, 0xbb743717ca275bac),     // Sunsoft2
    (94, 3, 0xd0a397186727310c),     // Uxrom
    (95, 11, 0x8ab6aae5f6f6703e),    // Namco108
    (97, 3, 0xe6c39e17e2af5503),     // TamS1
    (105, 12, 0xba4e1ba0a37a5df4),   // NesEvent
    (118, 20, 0x1ff809801bd60c17),   // Mmc3
    (119, 8214, 0xf5729b6ea6197dc4), // Mmc3
    (140, 4, 0xad002ab9f9463bec),    // Gxrom
    (152, 3, 0x97dda418d7ff1269),    // Bandai74161
    (153, 18, 0xb01d5ff71b94dac4),   // BandaiWram
    (154, 12, 0x0f67cc759ec2ed5b),   // Namco3453
    (155, 8, 0x5ff5653912c2808a),    // Mmc1
    (157, 286, 0xdf1b0d187cb8160c),  // Datach
    (159, 157, 0x796b0c9f9473b317),  // Bandai
    (180, 3, 0xd0a397186727310c),    // Uxrom
    (184, 3, 0xc41db217cf0f5a57),    // Sunsoft1
    (185, 3, 0xb1da1318e6b70b04),    // Cnrom185
    (206, 11, 0x8ab6aae5f6f6703e),   // Namco108
    (207, 143, 0x931ecea6e0e79946),  // X1005
    (210, 14, 0x5def53b532a6fe8a),   // Namco175
    (552, 5138, 0x6bebb60ca27af6bd), // X1017
];

/// The same for the submappers whose board saves another variant than submapper 0 does, on
/// [`cart`] with a NES 2.0 header: mapper number, submapper, length and hash.
const SUBMAPPERS: &[(u16, u8, usize, u64)] = &[
    (4, 1, 1046, 0xf881d83b86a8e0be), // Mmc6
    (4, 3, 21, 0x90c7def7513a439a),   // McAcc
];

/// The same for the machine state of an NROM console at power-on ([`Nes::state_contents`]):
/// CPU, PPU, APU, RAM and the rest.
const MACHINE: (usize, u64) = (14923, 0xc4bc75de936c503e);

const CHANGED: &str = "\
The save-state encoding changed. A save state holds the fields of each state in order, without \
their names, and savestate::VERSION does not change with them, so the states saved by earlier \
builds, and the movies recorded with them (a movie starts from a save state), no longer load in \
this build (\"cannot decode the save state\") or load into the wrong fields. That includes the \
movies check-regression.py plays on its base and the new build, which then compare nothing.
To keep them loading, leave the fields of the existing states alone: a board that needs more \
state saves a new MapperSnapshot variant, added at the end, from then on and still restores the \
old one; the rest of the console needs a new savestate::VERSION, and loading of the old one (as \
version 3 loads version 2).
To change the format anyway, or if only a power-on state changed, replace these lines in \
cores/okfc/okfc-core/tests/savestate_format.rs:";

/// A cartridge for mapper `n` in an iNES header, or in a NES 2.0 header with submapper `sub`
/// if that is not 0 or `n` is above 255: 32 KiB of PRG-ROM, which NROM takes too (256 KiB for
/// the NES-EVENT, which only exists with that), and 8 KiB of CHR-ROM (none for CPROM, which
/// only has CHR-RAM).
fn cart(n: u16, sub: u8) -> Cartridge {
    let [lo, hi] = n.to_le_bytes();
    let prg_banks = if n == 105 { 16 } else { 2 };
    let chr_banks = if n == 13 { 0 } else { 1 };
    let mut img = vec![b'N', b'E', b'S', 0x1A, prg_banks, chr_banks, lo << 4, lo & 0xF0];
    if sub != 0 || hi != 0 {
        img[7] |= 0x08;
        img.push(sub << 4 | hi);
    }
    img.resize(16 + usize::from(prg_banks) * 0x4000 + usize::from(chr_banks) * 0x2000, 0);
    Cartridge::from_bytes(&img).unwrap()
}

/// Name of the [`MapperSnapshot`](okfc_core::mapper::MapperSnapshot) variant of `snapshot`.
fn variant(snapshot: &impl std::fmt::Debug) -> String {
    format!("{snapshot:?}").chars().take_while(char::is_ascii_alphanumeric).collect()
}

/// Length and FNV-1a hash of the postcard encoding of `value`.
fn encoding(value: &impl Serialize) -> (usize, u64) {
    let bytes = postcard::to_allocvec(value).unwrap();
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    (bytes.len(), hash)
}

#[test]
fn save_state_encoding_is_unchanged() {
    let (mut supported, mut submappers, mut changed, mut added) =
        (Vec::new(), Vec::new(), String::new(), String::new());
    // NES 2.0 mapper numbers have 12 bits.
    for n in 0..=4095 {
        let mapper = match Mapper::new(&cart(n, 0)) {
            Ok(m) => m,
            Err(MapperError::Unsupported(_) | MapperError::Deprecated(..)) => continue,
            Err(e) => panic!("mapper {n} rejects the test cartridge: {e}"),
        };
        supported.push(n);
        let snapshot = mapper.snapshot();
        let (len, hash) = encoding(&snapshot);
        let line = format!("    ({n}, {len}, {hash:#018x}), // {}\n", variant(&snapshot));
        match BOARDS.iter().find(|b| b.0 == n) {
            Some(&(_, l, h)) if (l, h) == (len, hash) => {}
            Some(_) => changed += &line,
            None => added += &line,
        }
        for sub in 1..16 {
            let Ok(board) = Mapper::new(&cart(n, sub)) else { continue };
            let other = board.snapshot();
            if variant(&other) == variant(&snapshot) {
                continue;
            }
            submappers.push((n, sub));
            let (len, hash) = encoding(&other);
            let line = format!("    ({n}, {sub}, {len}, {hash:#018x}), // {}\n", variant(&other));
            match SUBMAPPERS.iter().find(|b| (b.0, b.1) == (n, sub)) {
                Some(&(_, _, l, h)) if (l, h) == (len, hash) => {}
                Some(_) => changed += &line,
                None => added += &line,
            }
        }
    }
    let machine = encoding(&Nes::new(&cart(0, 0)).unwrap().state_contents());
    if machine != MACHINE {
        changed = format!("const MACHINE: (usize, u64) = ({}, {:#018x});\n{changed}", machine.0, machine.1);
    }
    let gone: Vec<u16> = BOARDS.iter().map(|b| b.0).filter(|n| !supported.contains(n)).collect();
    let gone_sub: Vec<(u16, u8)> =
        SUBMAPPERS.iter().map(|b| (b.0, b.1)).filter(|ns| !submappers.contains(ns)).collect();

    let mut report = String::new();
    if !changed.is_empty() {
        report += &format!("{CHANGED}\n{changed}");
    }
    if !added.is_empty() {
        report += &format!(
            "These boards are new, so no state of theirs was saved before: add their lines to BOARDS \
             (SUBMAPPERS for those with a submapper) in cores/okfc/okfc-core/tests/savestate_format.rs:\n{added}"
        );
    }
    if !gone.is_empty() {
        report += &format!("These mappers are no longer supported: remove their lines from BOARDS: {gone:?}\n");
    }
    if !gone_sub.is_empty() {
        report += &format!(
            "These submappers are no longer supported or save the variant of submapper 0: remove their \
             lines from SUBMAPPERS: {gone_sub:?}\n"
        );
    }
    assert!(report.is_empty(), "\n{report}");
}
