//! paulb-nl's sfx_speed_test (scripts/fetch-test-roms.sh fetches it; without it the tests
//! print "skipping" and pass): the S-CPU counts iterations of a loop of its own while the GSU
//! runs 8192 iterations of one of its instructions from its RAM, and shows the count in hex on
//! BG1 (map at word $1000, the low byte of each entry an ASCII character). Any button starts
//! it; Left and Right switch between the page of instructions and that of plotting, Select
//! between 10.7 and 21.4 MHz, Y between the multiplier's speeds, B turns the cache on and off.
//!
//! The counts below are those of a GSU-2 (Yoshi's Island's) and of an MC1 (Star Fox's), as the
//! test's author photographed them; the test, run as an MC1, has the S-CPU clear GO before
//! each measure. One count is about 80.36 master cycles of the S-CPU's loop, so a GSU cycle
//! more per iteration adds about 102 counts at 21.4 MHz and 204 at 10.7. The console's counts
//! vary by one from run to run, and by a few per thousand from one cartridge to another (Stunt
//! Race FX's GSU-1, which reads version 4 too, counts 0.2% more than Yoshi's Island's, which
//! counts 0.1% less than the emulation): a count may differ by one and 1/600 of itself.

use std::path::Path;

use oksfc_core::Snes;
use oksfc_core::cart::Cartridge;
use oksfc_core::gsu::{GSU2, MC1};
use oksfc_core::io::buttons;

/// The test ROM on a console whose GSU is of version `version`.
fn console(version: u8) -> Option<Snes> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external/superfx/SuperFX.sfc");
    if !path.exists() {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", path.display());
        return None;
    }
    let cart = Cartridge::load(&path, &[]).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut snes = Snes::new(&cart, None).unwrap();
    snes.bus.gsu.as_mut().expect("the test ROM's board has a GSU").version = version;
    Some(snes)
}

/// The 32 rows of 32 characters of the map.
fn screen(snes: &Snes) -> Vec<String> {
    let vram = &snes.bus.ppu.vram;
    let ch = |w: u16| match w as u8 {
        c @ 0x20..0x7F => char::from(c),
        _ => ' ',
    };
    (0..32).map(|row| (0..32).map(|col| ch(vram[0x1000 + row * 32 + col])).collect()).collect()
}

/// Press `button` and run until the page it brings has been measured: the test blanks the
/// screen while it measures.
fn press(snes: &mut Snes, button: u16) -> Vec<String> {
    snes.set_pads([button, 0]);
    let mut blanked = false;
    for frame in 0..3000 {
        snes.run_frame();
        if frame == 2 {
            snes.set_pads([0, 0]);
        }
        let blank = snes.bus.ppu.forced_blank();
        if blanked && !blank {
            return screen(snes);
        }
        blanked |= blank;
    }
    panic!("the test did not finish:\n{}", screen(snes).join("\n"));
}

/// The count shown at row `row`, column `col` of `screen`.
fn count(screen: &[String], row: usize, col: usize) -> Option<u16> {
    screen.get(row).and_then(|r| r.get(col..col + 4)).and_then(|s| u16::from_str_radix(s, 16).ok())
}

/// The instructions of the first page, column by column, 26 to a column from row 2.
const NAMES: [&str; 78] = [
    "ADC R", "ADC #", "ADD R", "ADD #", "AND R", "AND #", "ALT1", "ALT2", "ALT3", "ASR", "BCC", "BCS", "BEQ", "BGE",
    "BIC R", "BIC #", "BLT", "BMI", "BNE", "BPL", "BRA", "BVC", "CACHE", "CMODE", "CMP", "COLOR", //
    "DEC", "DIV", "FMULT", "FROM", "GETB1", "GETB2", "GETBH", "GETBL", "GETBS", "GETC", "HIB", "IBT", "INC", "IWT",
    "JMP", "LDB", "LDW", "LINK", "LM", "LMS", "LMULT", "LOB", "LSR", "MERGE", "MOVE", "MOVES", //
    "MULT R", "MULT #", "NOP", "NOT", "OR RN", "OR #", "RAMB", "ROL", "ROMB", "ROR", "SBC", "SBK", "SEX", "SM", "SMS",
    "STB", "STW", "SUB R", "SUB #", "SWAP", "TO", "UMULT", "UMULT#", "WITH", "XOR R", "XOR #",
];

/// The plotting page's rows, each measured with 4, 16 and 256 colours.
const PLOTS: [&str; 19] = [
    "PLOT #00",
    "PLOT #A1",
    "PLOT #F0",
    "PLOT #FC",
    "PLOT #F0 B3",
    "PLOT #00 B0",
    "PLOT #A2 B0",
    "PLOT #A3 B1",
    "PLOT #A4 B4",
    "PLOT #A5 B4+1",
    "PLOT #00 TILE",
    "PLOT #A6 TILE",
    "PLOT #00 RPIX",
    "PLOT #A7 RPIX",
    "PLOT8#00 RPIX",
    "PLOT8#A8 RPIX",
    "PLOT #A9 NOPS",
    "RPIX",
    "RPIX INC R1",
];

/// A setting of the test.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Setting {
    mhz21: bool,
    ms1: bool,
    cache: bool,
}

/// The first page's counts with MS0, then those that differ with MS1.
fn instructions(s: Setting) -> Vec<u16> {
    let (ms0, ms1): (&str, &[(&str, u16)]) = match (s.mhz21, s.cache) {
        (true, false) => (
            "07F6 07F6 05F9 07F6 05F9 07F6 07F6 07F6 07F6 05F9 13E6 13E6 13E6 13E6 07F6 07F6 13E6 13E6 13E6 13E6 \
             13E6 13E6 0134 07F6 07F6 05F9 \
             05F9 07F6 0ABF 05F9 0CBD 0AC0 0CBD 0CBD 0CBD 0CBD 05F9 07F6 05F9 09F3 09F4 0A5A 09F4 05F9 0FEB 0DEE \
             0CBD 05F9 05F9 05F9 07F6 07F6 \
             085C 085C 05F9 05F9 05F9 07F6 07F6 05F9 07F6 05F9 07F6 0BF1 05F9 0FEB 0DEE 0A5A 09F4 05F9 07F6 05F9 \
             05F9 085C 085C 05F9 07F6 07F6",
            &[
                ("MULT R", 0x07F6),
                ("MULT #", 0x07F6),
                ("FMULT", 0x0928),
                ("LMULT", 0x0B25),
                ("UMULT", 0x07F6),
                ("UMULT#", 0x07F6),
            ],
        ),
        (true, true) => (
            "0199 0199 0133 0198 0134 0199 0199 0198 0198 0132 03FC 03FC 03FC 03FC 0199 0199 03FC 03FC 03FC 03FC \
             03FC 03FC 0134 019A 0199 0132 \
             0133 0198 0463 0132 04C9 0462 04C8 04C8 04C8 04C9 0132 0199 0133 01FE 01FF 03FC 052D 0133 065F 05FA \
             04C8 0133 0132 0133 0199 0198 \
             01FF 01FF 0133 0132 0133 0199 0199 0133 0199 0132 0199 03FC 0133 04C8 0462 0265 03FC 0133 0198 0133 \
             0133 01FF 01FE 0133 0199 0198",
            &[
                ("MULT R", 0x0199),
                ("MULT #", 0x0199),
                ("FMULT", 0x02CC),
                ("LMULT", 0x0331),
                ("UMULT", 0x0199),
                ("UMULT#", 0x0198),
                ("LDW", 0x052E),
            ],
        ),
        (false, false) => (
            "098E 098E 072B 098E 072B 098E 098E 098E 098E 072A 17E0 17E0 17E0 17E0 098E 098E 17E0 17E0 17E0 17E0 \
             17E0 17E0 0266 098D 098E 072B \
             072B 098E 0FEC 072B 10B8 0E54 10B7 10B8 10B8 10B7 072B 098E 072B 0BF1 0BF1 0F20 0E54 072B 157D 131A \
             124F 072B 072B 072B 098E 098E \
             0BF1 0BF1 072B 072B 072B 098E 098E 072B 098E 072B 098E 0CBD 072B 1183 0F20 0B26 0A5A 072B 098E 072B \
             072B 0BF1 0BF1 072B 098E 098E",
            &[
                ("MULT R", 0x098E),
                ("MULT #", 0x098E),
                ("FMULT", 0x0CBD),
                ("LMULT", 0x0F20),
                ("UMULT", 0x098E),
                ("UMULT#", 0x098E),
                ("LM", 0x157E),
                ("SM", 0x1182),
                ("MERGE", 0x072A),
                ("ASR", 0x072A),
            ],
        ),
        (false, true) => (
            "0331 0331 0265 0330 0266 0331 0331 0330 0330 0264 07F6 07F7 07F7 07F7 0331 0331 07F7 07F7 07F7 07F7 \
             07F7 07F7 0266 0332 0331 0264 \
             0265 0330 08C4 0264 07F8 072C 07F7 07F7 07F7 07F8 0264 0331 0265 03FB 03FC 0660 072B 0265 098F 08C3 \
             098E 0265 0264 0265 0331 0330 \
             03FC 03FD 0265 0264 0265 0331 0331 0265 0331 0264 0331 04C9 0265 0660 0594 0331 04C8 0265 0330 0265 \
             0265 03FD 03FC 0265 0331 0330",
            &[
                ("MULT R", 0x0331),
                ("MULT #", 0x0331),
                ("FMULT", 0x0595),
                ("LMULT", 0x0660),
                ("UMULT", 0x0331),
                ("UMULT#", 0x0330),
                ("GETB2", 0x072B),
            ],
        ),
    };
    let mut counts: Vec<u16> = ms0.split_whitespace().map(|h| u16::from_str_radix(h, 16).unwrap()).collect();
    assert_eq!(counts.len(), NAMES.len());
    if s.ms1 {
        for &(name, value) in ms1 {
            counts[NAMES.iter().position(|&n| n == name).unwrap()] = value;
        }
    }
    counts
}

/// The plotting page's counts, row by row with 4, 16 and 256 colours, then LJMP's.
fn plots(s: Setting) -> Vec<u16> {
    let text = match (s.mhz21, s.cache) {
        (true, false) => {
            "05FA 05FA 05FA 0686 0705 0803 05FA 05FA 0803 05F9 0705 0803 05FA 05FA 05FA 0686 0705 0803 \
             0686 0705 0804 0685 0705 0803 05FA 0705 0803 0686 0705 0804 \
             09F4 09F4 09F4 124F 1A44 2A2D 1649 2239 3A18 1649 2239 3A18 2436 3026 4805 2436 38E6 58BA \
             2A54 2AD3 2BD2 144C 203B 381A 1649 2239 3A18 236A"
        }
        (true, true) => {
            "0134 0132 0132 0134 0133 020B 0134 0132 020B 0133 0133 020B 0133 0132 0132 0134 0133 020B \
             0134 0133 020B 0133 0133 020B 0134 0133 020B 0134 0133 020B \
             0200 01FE 01FE 085D 1050 203A 0E55 1A43 3222 0E54 1A43 3222 111E 1D0C 34EB 111E 2567 453B \
             085D 085C 085C 0DEF 190D 31BC 0E54 1A43 3222 236A"
        }
        (false, false) => {
            "072B 072B 072B 0791 07F7 08C3 072B 072B 08C3 072B 07F7 08C3 072B 072B 072B 0791 07F7 08C3 \
             0791 07F7 08C3 0791 07F7 08C3 072B 07F7 08C3 0791 07F7 08C3 \
             0BF2 0BF2 0BF2 14B2 1F0A 3222 1D73 2BC6 486B 1D73 2BC6 486B 2E29 3C7B 5921 2E29 46D3 6D05 \
             3289 32EF 33BB 1B0F 2962 4607 1D73 2BC5 486A 2C91"
        }
        (false, true) => {
            "0266 0264 0264 0265 0265 027E 0266 0264 027F 0265 0265 027E 0265 0264 0264 0267 0265 027F \
             0265 0265 027E 0265 0264 027F 0266 0265 027E 0266 0265 027E \
             03FE 03FC 03FC 0A5A 13E5 26FD 131C 216D 3E12 131B 216D 3E12 18AE 26FE 43A4 18AE 3157 5788 \
             10B8 10B7 10B7 124F 20A1 3D46 131B 216D 3E12 2C91"
        }
    };
    let counts: Vec<u16> = text.split_whitespace().map(|h| u16::from_str_radix(h, 16).unwrap()).collect();
    assert_eq!(counts.len(), PLOTS.len() * 3 + 1);
    counts
}

/// The MC1's counts: of the first page, then of the plotting page as [`plots`] has them. It
/// multiplies at one speed: MS1 counts as MS0 (whose counts stand for those of 21.4 MHz with
/// MS1 and without the cache, which were not photographed). $FFFF: the GSU never stopped.
fn counts_mc1(s: Setting, plot_page: bool) -> Vec<u16> {
    let text = match (plot_page, s.mhz21, s.cache) {
        (false, false, false) => {
            "0990 0990 072C 0990 072C 0990 0990 0990 0990 072C 17E6 17E6 17E6 17E6 0990 0990 17E6 17E6 17E6 17E6 \
             17E6 17E6 072C 0990 0990 072C \
             072C 0990 0FF0 072C 10BC 0E58 10BB 10BC 10BB 10BC 072C 0990 072C 0BF4 0BF4 0E58 0D8B 072C 14B7 1253 \
             1253 072C 072C 072C 0990 0990 \
             0BF4 0BF3 072C 072C 072C 0990 0990 072C 0990 072C 0990 0CC0 072C 1187 0F24 0B28 0A5C 072C 0990 072C \
             072C 0BF4 0BF4 072C 0990 0990"
        }
        (false, false, true) => {
            "0990 0332 072D 0990 0266 072D 0332 072D 0990 072C 07F9 07F9 07F9 07F9 0332 072D 10BC 0D8C 0A5D 0A5D \
             0A5D 0A5D 072C 0331 0991 072C \
             0266 0990 0FF1 072C 07FA 0992 07FA 07F9 07F9 0BF5 072C 0331 04CA 0BF4 03FD 0661 072D 0266 0991 08C5 \
             0991 0266 072C 0266 0595 0990 \
             03FD 03FE 0266 072C 072C 0331 0990 072C 0332 072C 0990 04CA 0265 0662 0596 0332 04CA 0266 0990 072C \
             0266 0662 0BF3 072C 0332 0990"
        }
        (false, true, false) => {
            "07F8 07F8 05FA 07F8 05FA 07F8 07F8 07F8 07F8 05FA 13EB 13EA 13EB 13EA 07F8 07F8 13EA 13EB 13EA 13EB \
             13EA 13EB 05FA 07F8 07F8 05FA \
             05FA 07F8 0B28 05FA 0D8B 0BF4 0DF1 0DF2 0DF2 0D8C 05FA 07F8 05FA 09F6 09F6 0DF1 0C5A 05FA 1253 1055 \
             0D25 05FA 05FA 05FA 07F8 07F8 \
             09F6 09F5 05FA 05FA 05FA 07F8 07F8 05FA 07F8 05FA 07F8 FFFF 05FA FFFF FFFF FFFF FFFF 05FA 07F8 05FA \
             05FA 09F6 09F6 05FA 07F8 07F8"
        }
        (false, true, true) => {
            "07F8 019A 05FB 07F8 0134 05FB 019A 05FB 07F8 05FA 03FD 03FD 03FD 03FD 019A 05FB 0C5A 092B 05FB 05FB \
             05FB 05FB 05FA 019A 07F9 05FA \
             0134 07F8 0B29 05FA 0530 06C8 0530 052F 052F 08C5 05FA 019A 03FE 09F6 01FF 0463 0595 0134 06C7 0661 \
             04C9 0133 05FA 0134 03FE 07F8 \
             0200 0200 0134 05FA 05FA 019A 07F8 05FA 019A 05FA 07F8 03FE 0134 04CA 0463 0266 03FE 0134 07F8 05FA \
             0134 03FD 09F6 05FA 019A 07F8"
        }
        (true, false, false) => {
            "072D 072D 072D FFFF FFFF FFFF 072D 072D FFFF 072D FFFF FFFF 072D 072D 072D FFFF FFFF FFFF \
             FFFF FFFF FFFF FFFF FFFF FFFF 072D FFFF FFFF FFFF FFFF FFFF \
             0BF4 0BF5 0BF5 FFFF FFFF FFFF 1D7A 2BD0 487C 1D7A 2BD0 487C 2E34 3C8A 5936 2E34 4619 6C53 \
             3296 32FB 33C7 1B16 296C 4618 1D79 2BD0 487C 0E58"
        }
        (true, false, true) => {
            "0266 0266 0266 FFFF FFFF FFFF 0266 0267 0281 0266 0267 0280 FFFF FFFF FFFF 0267 0267 0281 \
             0267 0267 0280 0266 0266 0280 0266 0267 0281 0267 0267 0280 \
             03FF 03FF 03FF 0A5D 13EC 2709 0003 0003 0004 1320 2176 3E22 18B4 270A 43B6 18B4 3099 56D3 \
             FFFF FFFF FFFF 1B16 296C 4618 1D7A 2BCF 487C 0E57"
        }
        (true, true, false) => {
            "05FB 05FB 05FB FFFF FFFF FFFF 05FB 05FB FFFF 05FB FFFF FFFF 05FB 05FB 05FB FFFF FFFF FFFF \
             FFFF FFFF FFFF FFFF FFFF FFFF 05FB FFFF FFFF FFFF FFFF FFFF \
             09F7 09F7 09F6 FFFF FFFF FFFF 1AB0 2906 45B2 1AB0 2906 45B2 28A1 36F7 53A2 28A0 40EB 6726 \
             FFFF FFFF FFFF 18B2 2708 43B4 1AB0 2906 45B2 0BF4"
        }
        (true, true, true) => {
            "0134 0134 0134 FFFF FFFF FFFF 0134 0134 0274 0134 0141 0273 FFFF FFFF FFFF 0135 0141 0273 \
             0134 0141 0273 0134 0141 0273 0135 0142 0273 0134 0141 0273 \
             0201 0201 0201 09F7 1386 26A2 0003 0003 0003 10BC 1F12 3BBE 1387 21DD 3E89 1387 2B6B 51A6 \
             FFFF FFFF FFFF 18B2 2708 43B4 1AAF 2906 45B2 0BF4"
        }
    };
    text.split_whitespace().map(|h| u16::from_str_radix(h, 16).unwrap()).collect()
}

/// The counts that the emulation misses, at 21.4 MHz (or 10.7) with the cache (or without):
/// LJMP, by a cycle at 10.7 MHz; RPIX of 16 colours at the same pixel, which takes 2 cycles
/// less than at the next one at 21.4 MHz with the cache, as with no other setting or number of
/// colours; RPIX after a row of 8 pixels, by a cycle at 21.4 MHz without the cache; PLOT of
/// 4 colours into a new tile each time, by a cycle at 10.7 MHz without the cache.
const KNOWN: &[(&str, bool, bool)] = &[
    ("LJMP", false, false),
    ("LJMP", false, true),
    ("RPIX 16c", true, true),
    ("PLOT8#A8 RPIX 16c", true, false),
    ("PLOT8#A8 RPIX 256c", true, false),
    ("PLOT #A6 TILE 4c", false, false),
];

/// Whether the emulation of the MC1 misses the count of `what` with setting `s`, as it is
/// known to. At 10.7 MHz: the reads of RAM without the cache, by a cycle; RPIX after a row of
/// 8 pixels of 16 or 256 colours, by a cycle, as on the GSU-2 at 21.4 MHz; RPIX at a pixel
/// left transparent with the cache, where the console's GSU stops at once. At 21.4 MHz, what
/// reads RAM or the ROM buffer, multiplies, or plots 16 or 256 colours or into a new tile,
/// all of it slower on the console.
fn known_mc1(what: &str, s: Setting) -> bool {
    let reads = matches!(what, "LDB" | "LDW" | "LM" | "LMS");
    if !s.mhz21 {
        return reads && !s.cache
            || what.starts_with("PLOT8#A8 RPIX") && !what.ends_with(" 4c")
            || what.starts_with("PLOT #00 RPIX") && s.cache;
    }
    reads
        || what.starts_with("GET")
        || what.contains("MULT")
        || what.contains("RPIX")
        || what.contains("TILE")
        || what.ends_with(" 16c")
        || what.ends_with(" 256c")
}

/// A version of the GSU, its counts and those that the emulation is known to miss.
struct Chip {
    name: &'static str,
    version: u8,
    counts: fn(Setting, bool) -> Vec<u16>,
    known: fn(&str, Setting) -> bool,
}

const CHIP_GSU2: Chip = Chip {
    name: "GSU-2",
    version: GSU2,
    counts: |s, plot_page| if plot_page { plots(s) } else { instructions(s) },
    known: |what, s| KNOWN.contains(&(what, s.mhz21, s.cache)),
};

const CHIP_MC1: Chip = Chip { name: "MC1", version: MC1, counts: counts_mc1, known: known_mc1 };

/// A count that differs from the console's: what, with which setting, the console's count,
/// the emulated one.
struct Miss {
    what: String,
    setting: Setting,
    expected: u16,
    got: Option<u16>,
}

impl std::fmt::Display for Miss {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let s = self.setting;
        let clock = if s.mhz21 { "21" } else { "10" };
        let got = self.got.map_or("----".to_owned(), |g| format!("{g:04X}"));
        // GSU cycles per iteration: a count is 80.36 master cycles, 8192 iterations.
        let per = 80.357 / 8192.0 * if s.mhz21 { 1.0 } else { 0.5 };
        let off = self.got.map_or(f64::NAN, |g| (f64::from(g) - f64::from(self.expected)) * per);
        write!(
            f,
            "{:<14} {clock} MHz {} {:<8}: {:04X} expected, {got} ({off:+.1} cycles)",
            self.what,
            if s.ms1 { "MS1" } else { "MS0" },
            if s.cache { "cache" } else { "no cache" },
            self.expected
        )
    }
}

/// The counts of the page on `screen` against `chip`'s, those that differ by more than they
/// may added to `misses`: the number compared, and that of counts where the console's GSU never
/// stopped, which the emulation's does.
fn compare(chip: &Chip, screen: &[String], s: Setting, plot_page: bool, misses: &mut Vec<Miss>) -> (usize, usize) {
    let expected = (chip.counts)(s, plot_page);
    let (mut compared, mut hung) = (0, 0);
    let mut check = |what: String, expected: u16, got: Option<u16>| {
        if expected == 0xFFFF {
            hung += 1;
            return;
        }
        compared += 1;
        if got.is_none_or(|g| g.abs_diff(expected) > 1 + expected / 600) {
            misses.push(Miss { what, setting: s, expected, got });
        }
    };
    if plot_page {
        assert_eq!(expected.len(), PLOTS.len() * 3 + 1);
        for (i, name) in PLOTS.iter().enumerate() {
            for (j, (col, colors)) in [(14, 4), (19, 16), (24, 256)].into_iter().enumerate() {
                check(format!("{name} {colors}c"), expected[i * 3 + j], count(screen, 3 + i, col));
            }
        }
        check("LJMP".to_owned(), expected[PLOTS.len() * 3], count(screen, 23, 5));
    } else {
        assert_eq!(expected.len(), NAMES.len());
        for (i, name) in NAMES.iter().enumerate() {
            check((*name).to_owned(), expected[i], count(screen, 2 + i % 26, (i / 26) * 11 + 6));
        }
    }
    (compared, hung)
}

/// Every setting of both pages, the counts against those of `chip`.
fn speed_test(chip: &Chip) {
    let Some(mut snes) = console(chip.version) else { return };
    for _ in 0..30 {
        snes.run_frame();
    }
    let mut s = Setting { mhz21: false, ms1: false, cache: false };
    let mut plot_page = false;
    let (mut misses, mut compared, mut hung) = (Vec::new(), 0, 0);
    // Through the 16 settings and pages, one button at a time.
    let mut screen = press(&mut snes, buttons::A);
    for step in 0..16u32 {
        if step > 0 {
            let button = match step.trailing_zeros() {
                0 => {
                    s.mhz21 = !s.mhz21;
                    buttons::SELECT
                }
                1 => {
                    s.cache = !s.cache;
                    buttons::B
                }
                2 => {
                    plot_page = !plot_page;
                    buttons::RIGHT
                }
                _ => {
                    s.ms1 = !s.ms1;
                    buttons::Y
                }
            };
            screen = press(&mut snes, button);
        }
        let header = &screen[0];
        assert!(
            header.contains(if s.mhz21 { "21MHZ" } else { "10MHZ" })
                && header.contains(if s.ms1 { "MS1" } else { "MS0" })
                && header.contains(if s.cache { "CACHE ON" } else { "NO CACHE" })
                && header.ends_with(&format!("VC{:02X}", chip.version)),
            "{s:?} but the screen shows:\n{}",
            screen.join("\n")
        );
        if std::env::var_os("SFX_SCREENS").is_some() {
            eprintln!("{}\n", screen.join("\n"));
        }
        let (c, h) = compare(chip, &screen, s, plot_page, &mut misses);
        (compared, hung) = (compared + c, hung + h);
    }
    let (known, new): (Vec<Miss>, Vec<Miss>) = misses.into_iter().partition(|m| (chip.known)(&m.what, m.setting));
    for m in &new {
        eprintln!("{m}");
    }
    for m in &known {
        eprintln!("{m} (known)");
    }
    eprintln!(
        "sfx_speed_test ({}): {} of {compared} counts off, {} of them known; {hung} not compared, the console's GSU \
         never stopping",
        chip.name,
        new.len() + known.len(),
        known.len()
    );
    assert!(new.is_empty(), "{} counts off beyond the known ones", new.len());
}

#[test]
fn sfx_speed_test_gsu2() {
    speed_test(&CHIP_GSU2);
}

#[test]
fn sfx_speed_test_mc1() {
    speed_test(&CHIP_MC1);
}
