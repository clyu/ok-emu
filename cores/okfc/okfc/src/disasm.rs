//! `ok-emu disasm`: 6502 disassembly of PRG-ROM straight from the file.
//!
//! Nothing runs, so no mapper is needed. That serves the two cases the MCP `disassemble`
//! tool, which reads the address space of a running game, cannot: a ROM whose board okfc
//! does not support yet (to see how the game drives a board being added) and banks the game
//! has not mapped in. What only the board knows is where each bank appears, so the caller
//! places one window of PRG-ROM in the CPU's address space. By default the end of PRG-ROM
//! ends at $FFFF: boards that fix a bank fix the last one, which holds the vectors.
//!
//! `--writes` looks through all of PRG-ROM instead, for the instructions that write an
//! address range: how a game drives a board's registers, wherever its code lies, or where
//! it changes a variable. Which bytes are code is not known, so it keeps the writes that the
//! instructions around them make look like code (see [`writes`]); data still adds some, the
//! more the wider the range.

use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::bail;
use okfc_core::cart::Cartridge;
use okfc_core::cpu::disasm::Decoded;
use okfc_core::cpu::opcodes::{Access, AddrMode, Mnemonic};

/// Where the listing starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Addr(u16),
    /// The address in a vector at the end of PRG-ROM: 0 NMI, 1 reset, 2 IRQ.
    Vector(usize),
}

pub fn parse_start(s: &str) -> Result<Start, String> {
    match s.to_ascii_lowercase().as_str() {
        "nmi" => Ok(Start::Vector(0)),
        "reset" => Ok(Start::Vector(1)),
        "irq" => Ok(Start::Vector(2)),
        _ => crate::parse_hex16(s).map(Start::Addr),
    }
}

pub fn parse_offset(s: &str) -> Result<usize, String> {
    let s = s.trim_start_matches("0x").trim_start_matches('$');
    usize::from_str_radix(s, 16).map_err(|e| format!("invalid hex offset '{s}': {e}"))
}

/// Addresses `lo..=hi`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub lo: u16,
    pub hi: u16,
}

pub fn parse_range(s: &str) -> Result<Range, String> {
    let (lo, hi) = match s.split_once('-') {
        Some((lo, hi)) => (crate::parse_hex16(lo)?, crate::parse_hex16(hi)?),
        None => (crate::parse_hex16(s)?, crate::parse_hex16(s)?),
    };
    if lo > hi {
        return Err(format!("the range {s} ends before it starts"));
    }
    Ok(Range { lo, hi })
}

#[derive(Debug)]
pub struct DisasmOptions {
    pub rom: PathBuf,
    pub origin: Option<u16>,
    pub offset: Option<usize>,
    pub start: Option<Start>,
    pub count: usize,
    pub writes: Option<Range>,
}

pub fn run(opts: &DisasmOptions) -> anyhow::Result<()> {
    let cart = crate::load_cart(&opts.rom)?;
    match opts.writes {
        Some(range) => print!("{}", writes(&cart, range)),
        None => print!("{}", listing(&cart, opts)?),
    }
    Ok(())
}

/// PRG-ROM from `offset` on, at CPU addresses `origin..end`.
struct Window {
    origin: u16,
    offset: usize,
    end: usize,
}

impl Window {
    fn new(prg_len: usize, origin: Option<u16>, offset: Option<usize>) -> anyhow::Result<Self> {
        let space = |origin: u16| 0x10000 - usize::from(origin);
        let (origin, offset) = match (origin, offset) {
            (None, None) => {
                let len = prg_len.min(0x8000);
                ((0x10000 - len) as u16, prg_len - len)
            }
            (Some(origin), None) => match prg_len.checked_sub(space(origin)) {
                Some(offset) => (origin, offset),
                None => bail!("PRG-ROM is shorter than ${origin:04X}-$FFFF: give --offset"),
            },
            (origin, Some(offset)) => (origin.unwrap_or(0x8000), offset),
        };
        if offset >= prg_len {
            bail!("offset ${offset:X} lies past the end of PRG-ROM (${prg_len:X} bytes)");
        }
        let end = usize::from(origin) + space(origin).min(prg_len - offset);
        Ok(Self { origin, offset, end })
    }

    fn holds(&self, addr: usize) -> bool {
        (usize::from(self.origin)..self.end).contains(&addr)
    }

    fn rom_offset(&self, addr: usize) -> usize {
        self.offset + addr - usize::from(self.origin)
    }
}

fn size_text(len: usize) -> String {
    if len.is_multiple_of(1024) { format!("{} KiB", len / 1024) } else { format!("{len} bytes") }
}

/// The listing: comment lines on the ROM and the window, then one line per instruction with
/// the CPU address, the PRG-ROM offset, the bytes and the instruction ('*' if unofficial).
pub fn listing(cart: &Cartridge, opts: &DisasmOptions) -> anyhow::Result<String> {
    let prg = &cart.prg_rom;
    let w = Window::new(prg.len(), opts.origin, opts.offset)?;
    let vectors = (prg.len() >= 6).then(|| {
        let at = |i: usize| u16::from_le_bytes([prg[prg.len() - 6 + 2 * i], prg[prg.len() - 5 + 2 * i]]);
        [at(0), at(1), at(2)]
    });
    let at_top = w.end == 0x10000 && w.rom_offset(w.end) == prg.len();
    let start = match (opts.start, vectors) {
        (Some(Start::Addr(addr)), _) => addr,
        (Some(Start::Vector(i)), Some(v)) => v[i],
        (Some(Start::Vector(_)), None) => bail!("PRG-ROM is too short to hold vectors"),
        (None, Some(v)) if at_top && w.holds(usize::from(v[1])) => v[1],
        (None, _) => w.origin,
    };
    if !w.holds(usize::from(start)) {
        bail!("${start:04X} lies outside the window, ${:04X}-${:04X}", w.origin, w.end - 1);
    }

    let mut out = String::new();
    let _ = writeln!(out, "; mapper {}, PRG-ROM {}", cart.header.mapper, size_text(prg.len()));
    let _ = writeln!(
        out,
        "; PRG-ROM ${:X}-${:X} at ${:04X}-${:04X}",
        w.offset,
        w.rom_offset(w.end) - 1,
        w.origin,
        w.end - 1
    );
    if let Some([nmi, reset, irq]) = vectors {
        let _ = writeln!(out, "; vectors at the end of PRG-ROM: NMI ${nmi:04X}, reset ${reset:04X}, IRQ ${irq:04X}");
    }
    let peek = |a: u16| if w.holds(usize::from(a)) { prg[w.rom_offset(usize::from(a))] } else { 0 };
    let mut addr = usize::from(start);
    for _ in 0..opts.count {
        if addr == w.end {
            let _ = writeln!(out, "; end of the window");
            break;
        }
        let d = Decoded::decode(addr as u16, peek);
        let size = usize::from(d.size());
        if addr + size > w.end {
            let _ = writeln!(out, "; the instruction at ${addr:04X} runs past the end of the window");
            break;
        }
        let bytes: Vec<String> = d.bytes[..size].iter().map(|b| format!("{b:02X}")).collect();
        let star = if d.info.official { ' ' } else { '*' };
        let _ = writeln!(out, "{addr:04X} [{:05X}]  {:<8} {star}{}", w.rom_offset(addr), bytes.join(" "), d.text());
        addr += size;
    }
    Ok(out)
}

/// How many instructions before each write `writes` shows: enough for the load of the value
/// written and an index register.
const CONTEXT: usize = 2;

/// How many instructions before and after a write must be `plausible` for it to count, unless
/// one that ends the flow of control comes sooner: what lies beyond that can be data.
const CHECK_BEFORE: usize = 4;
const CHECK_AFTER: usize = 2;

/// Whether `d` writes an address in `range`: by the address it names, as the index registers
/// are not known; writes through a pointer name none.
fn writes_to(d: &Decoded, range: Range) -> bool {
    let addr = match d.info.mode {
        AddrMode::Abs | AddrMode::Abx | AddrMode::Aby => d.op16(),
        AddrMode::Zp | AddrMode::Zpx | AddrMode::Zpy => u16::from(d.op8()),
        _ => return false,
    };
    matches!(d.info.access, Access::Write | Access::Rmw) && (range.lo..=range.hi).contains(&addr)
}

/// Whether `d` can be code: data decoded as code is full of BRKs (from its zeros) and
/// unofficial opcodes, which games hardly use.
fn plausible(d: &Decoded) -> bool {
    d.info.official && d.info.opcode != 0x00
}

fn ends_flow(d: &Decoded) -> bool {
    matches!(d.info.mnemonic, Mnemonic::RTS | Mnemonic::RTI | Mnemonic::JMP)
}

/// PRG-ROM decoded from `offset` (the address only matters to branches, whose targets
/// `writes` does not show).
fn decode(prg: &[u8], offset: usize) -> Decoded {
    Decoded::decode(0, |a| prg.get(offset + usize::from(a)).copied().unwrap_or(0))
}

/// `plausible` instructions that lead to `offset`: `CHECK_BEFORE` of them, or fewer after
/// one that ends the flow of control or from the start of PRG-ROM. Where code starts is not
/// known, so each byte back to the room of `CHECK_BEFORE` instructions is tried as a start,
/// farthest first, and the first whose run of `plausible` ones lands on `offset` and is long
/// enough is taken.
fn lead_in(prg: &[u8], offset: usize) -> Option<Vec<(usize, Decoded)>> {
    for start in offset.saturating_sub(3 * CHECK_BEFORE)..=offset {
        let mut run = Vec::new();
        let mut at = start;
        while at < offset {
            let d = decode(prg, at);
            if !plausible(&d) {
                break;
            }
            run.push((at, d));
            at += usize::from(run[run.len() - 1].1.size());
        }
        if at != offset {
            continue;
        }
        let from_flow_end = run.iter().rposition(|(_, d)| ends_flow(d));
        if let Some(i) = from_flow_end {
            return Some(run.split_off(i));
        }
        if run.len() >= CHECK_BEFORE || start == 0 {
            return Some(run.split_off(run.len().saturating_sub(CHECK_BEFORE)));
        }
    }
    None
}

/// Whether the instructions after `offset` are `plausible` for `CHECK_AFTER` of them or up to
/// one that ends the flow of control.
fn plausible_after(prg: &[u8], mut offset: usize) -> bool {
    for _ in 0..CHECK_AFTER {
        let d = decode(prg, offset);
        if !plausible(&d) {
            return false;
        }
        if ends_flow(&d) {
            break;
        }
        offset += usize::from(d.size());
    }
    true
}

/// The instructions in PRG-ROM that write an address in `range`, marked with '>', each after
/// the `CONTEXT` instructions before it, with PRG-ROM offsets for addresses: where a bank
/// appears is not known, so branches give their distance (`*+5`).
///
/// Every byte is tried as the start of a write, as code need not lie where decoding PRG-ROM
/// from its start falls into step (one game's bank switch followed a table that kept such a
/// decoding out of step until two instructions before it), and each write found has to be
/// `plausible` with the instructions around it, which most of those in data are not.
pub fn writes(cart: &Cartridge, range: Range) -> String {
    let prg = &cart.prg_rom;
    let mut out = String::new();
    let _ = writeln!(out, "; mapper {}, PRG-ROM {}", cart.header.mapper, size_text(prg.len()));
    let _ = writeln!(
        out,
        "; writes to ${:04X}-${:04X} by PRG-ROM offset; data decoded as code can add false ones",
        range.lo, range.hi
    );
    let line = |out: &mut String, mark: char, offset: usize, d: &Decoded| {
        let size = usize::from(d.size());
        let bytes: Vec<String> = d.bytes[..size].iter().map(|b| format!("{b:02X}")).collect();
        let text = match d.info.mode {
            AddrMode::Rel => format!("{} *{:+}", d.info.mnemonic.as_str(), i16::from(d.op8() as i8) + 2),
            _ => d.text(),
        };
        // No '*': unofficial opcodes are not `plausible`, so none are shown.
        let _ = writeln!(out, "{mark} {offset:05X}  {:<8}  {text}", bytes.join(" "));
    };
    let (mut shown_to, mut found, mut dropped) = (0, 0, 0);
    for offset in 0..prg.len() {
        let d = decode(prg, offset);
        let size = usize::from(d.size());
        if offset + size > prg.len() || !writes_to(&d, range) {
            continue;
        }
        let lead_in = lead_in(prg, offset);
        let Some(before) = lead_in.filter(|_| plausible(&d) && plausible_after(prg, offset + size)) else {
            dropped += 1;
            continue;
        };
        let context: Vec<_> = before.iter().rev().take(CONTEXT).rev().filter(|(o, _)| *o >= shown_to).collect();
        let first = context.first().map_or(offset, |(o, _)| *o);
        if found > 0 && first > shown_to {
            let _ = writeln!(out, "--");
        }
        for (o, c) in context {
            line(&mut out, ' ', *o, c);
        }
        line(&mut out, '>', offset, &d);
        shown_to = offset + size;
        found += 1;
    }
    let _ = writeln!(
        out,
        "; {found} found, and {dropped} left out next to BRKs or unofficial opcodes, as in data; read one in place with --offset and --origin"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An iNES image of mapper 90, a board okfc does not support, with 16 KiB banks of NOPs
    /// ($EA) that start with `LDA #bank` and end with `JMP $E000` at $3FF0, an unofficial NOP
    /// ($1A) at $3FF3, `LDA $E001` at $3FF9 and the vectors: NMI $E001, reset $E000, IRQ
    /// $E002 (whose last byte, $E0, is the opcode of a 2-byte CPX).
    fn cart(banks: u8) -> Cartridge {
        let mut image = vec![b'N', b'E', b'S', 0x1A, banks, 0, 0xA0, 0x50, 0, 0, 0, 0, 0, 0, 0, 0];
        for bank in 0..banks {
            let mut prg = vec![0xEA; 0x4000];
            prg[..2].copy_from_slice(&[0xA9, bank]);
            prg[0x3FF0..0x3FF4].copy_from_slice(&[0x4C, 0x00, 0xE0, 0x1A]);
            prg[0x3FF9..].copy_from_slice(&[0xAD, 0x01, 0xE0, 0x00, 0xE0, 0x02, 0xE0]);
            image.extend(prg);
        }
        Cartridge::from_bytes(&image).unwrap()
    }

    fn list(banks: u8, origin: Option<u16>, offset: Option<usize>, start: Option<Start>, count: usize) -> String {
        let opts = DisasmOptions { rom: PathBuf::new(), origin, offset, start, count, writes: None };
        listing(&cart(banks), &opts).unwrap_or_else(|e| format!("error: {e}"))
    }

    /// The instruction lines.
    fn code(listing: &str) -> Vec<&str> {
        listing.lines().filter(|l| !l.starts_with(';')).collect()
    }

    #[test]
    fn last_32_kib_at_the_top_from_the_reset_vector() {
        assert_eq!(
            list(8, None, None, None, 2),
            "; mapper 90, PRG-ROM 128 KiB\n\
             ; PRG-ROM $18000-$1FFFF at $8000-$FFFF\n\
             ; vectors at the end of PRG-ROM: NMI $E001, reset $E000, IRQ $E002\n\
             E000 [1E000]  EA        NOP\n\
             E001 [1E001]  EA        NOP\n"
        );
        let l = list(8, None, None, Some(Start::Addr(0x8000)), 1);
        assert_eq!(code(&l), ["8000 [18000]  A9 06     LDA #$06"]);
    }

    #[test]
    fn small_prg_rom_ends_at_the_top() {
        let l = list(1, None, None, None, 1);
        assert!(l.starts_with("; mapper 90, PRG-ROM 16 KiB\n; PRG-ROM $0-$3FFF at $C000-$FFFF\n"), "{l}");
        assert_eq!(code(&l), ["E000 [02000]  EA        NOP"]);
    }

    #[test]
    fn window_from_origin_and_offset() {
        // Bank 2 at $8000, alone: the window ends with PRG-ROM, short of $FFFF.
        let l = list(3, Some(0x8000), Some(0x8000), None, 1);
        assert!(l.contains("\n; PRG-ROM $8000-$BFFF at $8000-$BFFF\n"), "{l}");
        assert_eq!(code(&l), ["8000 [08000]  A9 02     LDA #$02"]);
        // An offset alone puts it at $8000, and the reset vector, read from the end of
        // PRG-ROM but not mapped there, is not where the listing starts.
        let l = list(8, None, Some(0x4000), None, 1);
        assert!(l.contains("\n; PRG-ROM $4000-$BFFF at $8000-$FFFF\n"), "{l}");
        assert_eq!(code(&l), ["8000 [04000]  A9 01     LDA #$01"]);
        // An origin alone keeps the end of PRG-ROM at $FFFF.
        let l = list(8, Some(0xC000), None, None, 1);
        assert!(l.contains("\n; PRG-ROM $1C000-$1FFFF at $C000-$FFFF\n"), "{l}");
        assert_eq!(code(&l), ["E000 [1E000]  EA        NOP"]);
        assert_eq!(list(1, Some(0x8000), None, None, 1), "error: PRG-ROM is shorter than $8000-$FFFF: give --offset");
        assert_eq!(
            list(1, None, Some(0x4000), None, 1),
            "error: offset $4000 lies past the end of PRG-ROM ($4000 bytes)"
        );
    }

    #[test]
    fn vectors_and_unofficial_opcodes() {
        assert_eq!(code(&list(2, None, None, Some(Start::Vector(2)), 1)), ["E002 [06002]  EA        NOP"]);
        assert_eq!(code(&list(2, None, None, Some(Start::Vector(0)), 1)), ["E001 [06001]  EA        NOP"]);
        assert_eq!(
            code(&list(2, None, None, Some(Start::Addr(0xFFF0)), 3)),
            ["FFF0 [07FF0]  4C 00 E0  JMP $E000", "FFF3 [07FF3]  1A       *NOP", "FFF4 [07FF4]  EA        NOP"]
        );
        assert_eq!(
            list(2, Some(0xC000), Some(0), Some(Start::Addr(0x8000)), 1),
            "error: $8000 lies outside the window, $C000-$FFFF"
        );
    }

    #[test]
    fn stops_at_the_end_of_the_window() {
        let l = list(2, None, None, Some(Start::Addr(0xFFFD)), 10);
        assert!(
            l.ends_with(
                "FFFD [07FFD]  E0 02     CPX #$02\n; the instruction at $FFFF runs past the end of the window\n"
            ),
            "{l}"
        );
        // $1FF4 at $E000 puts bank 0's unofficial NOP at $FFFF, the end of the window.
        let l = list(2, Some(0xE000), Some(0x1FF4), Some(Start::Addr(0xFFFC)), 10);
        assert!(
            l.ends_with("FFFC [03FF0]  4C 00 E0  JMP $E000\nFFFF [03FF3]  1A       *NOP\n; end of the window\n"),
            "{l}"
        );
    }

    /// A 16 KiB iNES image of mapper 90 of zeros (BRKs, as in data) but for `code`.
    fn cart_with(code: &[(usize, &[u8])]) -> Cartridge {
        let mut image = vec![b'N', b'E', b'S', 0x1A, 1, 0, 0xA0, 0x50, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut prg = vec![0; 0x4000];
        for &(offset, bytes) in code {
            prg[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
        image.extend(prg);
        Cartridge::from_bytes(&image).unwrap()
    }

    #[test]
    fn writes_with_the_instructions_before_them() {
        let cart = cart_with(&[
            // LDX #0; LDA #1; BNE *+2; INY; STA $9003; STA $9004; RTS
            (0x100, &[0xA2, 0x00, 0xA9, 0x01, 0xD0, 0x00, 0xC8, 0x8D, 0x03, 0x90, 0x8D, 0x04, 0x90, 0x60]),
            // RTS; STA $9000,X (a routine's first instruction); RTS
            (0x200, &[0x60, 0x9D, 0x00, 0x90, 0x60]),
            // Data: JAM; STA $9005; BRK
            (0x300, &[0x02, 0x8D, 0x05, 0x90]),
            // A table's last byte, an unofficial opcode that swallows the LDA after it when
            // decoded from the table: LDA #1; LDX #2; LDY #3; NOP; STA $9007; RTS
            (0x400, &[0xEF, 0xA9, 0x01, 0xA2, 0x02, 0xA0, 0x03, 0xEA, 0x8D, 0x07, 0x90, 0x60]),
        ]);
        assert_eq!(
            writes(&cart, Range { lo: 0x9000, hi: 0x9FFF }),
            "; mapper 90, PRG-ROM 16 KiB\n\
             ; writes to $9000-$9FFF by PRG-ROM offset; data decoded as code can add false ones\n  \
             00104  D0 00     BNE *+2\n  \
             00106  C8        INY\n\
             > 00107  8D 03 90  STA $9003\n\
             > 0010A  8D 04 90  STA $9004\n\
             --\n  \
             00200  60        RTS\n\
             > 00201  9D 00 90  STA $9000,X\n\
             --\n  \
             00405  A0 03     LDY #$03\n  \
             00407  EA        NOP\n\
             > 00408  8D 07 90  STA $9007\n\
             ; 4 found, and 1 left out next to BRKs or unofficial opcodes, as in data; read one in place with --offset and --origin\n"
        );
    }

    #[test]
    fn writes_to_zero_page_but_not_through_pointers() {
        // LDA #5; LDX #0; LDY #0; NOP; STA $75; STA $0075; STA ($75),Y; RTS
        let program: &[u8] =
            &[0xA9, 0x05, 0xA2, 0x00, 0xA0, 0x00, 0xEA, 0x85, 0x75, 0x8D, 0x75, 0x00, 0x91, 0x75, 0x60];
        let found = writes(&cart_with(&[(0x100, program)]), parse_range("0075").unwrap());
        assert_eq!(
            code(&found),
            [
                "  00104  A0 00     LDY #$00",
                "  00106  EA        NOP",
                "> 00107  85 75     STA $75",
                "> 00109  8D 75 00  STA $0075"
            ]
        );
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("8000-FFFF"), Ok(Range { lo: 0x8000, hi: 0xFFFF }));
        assert_eq!(parse_range("$079F"), Ok(Range { lo: 0x079F, hi: 0x079F }));
        assert_eq!(parse_range("9FFF-9000"), Err("the range 9FFF-9000 ends before it starts".to_string()));
    }
}
