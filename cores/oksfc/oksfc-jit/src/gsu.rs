//! The Super FX's GSU compiled: blocks of its code, run where [`Gsu::compiled_may_run`]
//! allows, the interpreter running the rest. [`decode_block`] says what a block holds.
//!
//! Code is compiled as it runs from the cache, or from ROM ([`Mode::rom`]), the second time that
//! a run starts at it (or the first: [`crate::gsu_engine`]); code read from RAM, or from the
//! cache's window loading more than the byte read, is the interpreter's.
//!
//! A block of code in the cache runs only while its bytes are in the cache's window, loaded
//! and as they were compiled, which it checks as it starts for those up to its first
//! conditional branch or the first byte of a line, and after each such branch not taken and
//! before each step that reads such a byte for those up to the next (the GSU-2 loads only the
//! bytes it runs, so the code past a branch, or in a line it has not run into, is often not
//! there yet):
//! every byte of code it reads then comes from the cache at a cycle's cost, as the
//! interpreter would read it, but for its first, which the MC1 may have read again from ROM
//! ([`Mode::refill`]). It is compiled from the bytes that the cache holds or will hold once
//! they are loaded, so that it runs as soon as they are.
//!
//! A block of code in ROM is compiled from the bank it was read from, and runs while every byte
//! of it is read from ROM alone, one at a time: its bytes lie all out of the cache's window,
//! or all in it ([`Mode::inside`]), where they are not loaded yet and are read one after the
//! other, so that the GSU-2 loads each as it reads it and the MC1 the bytes of the lines it
//! fills, which the block does as it reads them; it checks that as it starts and after each
//! conditional branch not taken, as above. A jump reads its target in ROM itself where that
//! loads nothing (on the GSU-2, out of the window from out of it; on the MC1, out of the window
//! or a byte in it that is neither loaded nor the first of its line nor in the line filled).
//! The block ends with an instruction whose next byte lies across the window's edge, or in
//! the window starts a line, which the cache may hold ([`BlockEnd::Read`]).
//!
//! Where a byte of code is read otherwise than the block reads it itself, the target of a jump
//! from the cache that the cache does not hold as it is, or from ROM that the cache has, loads
//! or fills, the byte that ends a block of code in ROM, or in the cache the byte after a
//! stretch's first instruction where the stretch's bytes are not as compiled (often not
//! loaded), the interpreter's read reads it ([`Gsu::compiled_read_code`]), and the code goes on
//! in the block of where the byte came from: the cache, or ROM in or out of the window, in the
//! bank that PBR held as a block of the cache was compiled. The GSU-2 loads the rest of a
//! line that a jump leaves and the bytes before the target in its line, so that a jump's
//! target read so goes on in a block only out of the window, from the cache: elsewhere the
//! interpreter runs the instruction after the jump.
//!
//! A block starts right after the instruction before it (no jump left a byte of its target
//! to be read). Keys hold what the compiled code takes as known besides its bytes: the
//! prefixes in effect as it starts, the chip's version, its clock's speed and its
//! multiplier's, and where the code comes from.

use oksfc_core::gsu::{CACHE_SIZE, Gsu, MC1, sfr};

/// Instructions in a block at most.
pub const MAX_INSNS: usize = 48;
/// Bytes a block reads at most, which its start compares with the cache.
pub const MAX_BYTES: u16 = 96;

/// The prefixes in effect as an instruction starts: ALT1 (bit 0 of `alt`) and ALT2 (bit 1),
/// B (WITH came before), and the source and destination registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Prefix {
    pub alt: u8,
    pub b: bool,
    pub sreg: u8,
    pub dreg: u8,
}

impl Prefix {
    pub fn of(gsu: &Gsu) -> Self {
        Self { alt: (gsu.sfr >> 8) as u8 & 3, b: gsu.sfr & sfr::B != 0, sreg: gsu.sreg, dreg: gsu.dreg }
    }

    /// SFR's bits of them.
    pub fn sfr_bits(self) -> u16 {
        u16::from(self.alt) << 8 | if self.b { sfr::B } else { 0 }
    }

    /// The prefixes after the instruction `op`: those it sets, the same after a branch, and
    /// none after the others.
    pub fn after(self, op: u8) -> Self {
        let n = op & 15;
        match op {
            0x05..=0x0F => self,
            0x10..=0x1F if !self.b => Self { dreg: n, ..self },
            0x20..=0x2F => Self { sreg: n, dreg: n, b: true, ..self },
            0x3D => Self { alt: self.alt | 1, ..self },
            0x3E => Self { alt: self.alt | 2, ..self },
            0x3F => Self { alt: 3, ..self },
            0xB0..=0xBF if !self.b => Self { sreg: n, ..self },
            _ => Self::default(),
        }
    }
}

/// What the compiled code of a block depends on besides its bytes and the prefixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Mode {
    pub mc1: bool,
    /// CLSR: the GSU runs at 21 MHz.
    pub fast_clock: bool,
    /// CFGR's MS0: the multiplier's fast mode (which the MC1 does not have).
    pub fast_multiplier: bool,
    /// The code is read from ROM ([`Gsu::code_from_rom`]), in bank `pbr`, not from the cache.
    pub rom: bool,
    /// Code read from ROM lies in the cache's window.
    pub inside: bool,
    /// The MC1 fills, as code in ROM in the window starts, the line of the byte after the
    /// block's first, which is not the line's first.
    pub fills: bool,
    /// PBR: the bank of code read from ROM, or of the code that the cache's lines not loaded
    /// load (games run code of several banks at the same addresses of the cache, whose blocks
    /// then do not take each other's place).
    pub pbr: u8,
    /// The MC1 reads the first byte of code in the cache again from ROM
    /// ([`Gsu::code_refilled`]).
    pub refill: bool,
}

impl Mode {
    /// The mode of the instruction at `addr`, in the pipeline of `gsu`.
    pub fn of(gsu: &Gsu, addr: u16) -> Self {
        let (mc1, rom) = (gsu.version == MC1, gsu.code_from_rom());
        let inside = rom && in_window(gsu, addr);
        let next = addr.wrapping_add(1);
        Self {
            mc1,
            fast_clock: gsu.clsr & 1 != 0,
            fast_multiplier: gsu.cfgr & 0x20 != 0,
            rom,
            inside,
            fills: inside && mc1 && next & 15 != 0 && gsu.fills_line_of(next),
            pbr: gsu.pbr,
            refill: !rom && gsu.code_refilled(),
        }
    }
}

/// Whether `addr` lies in the cache's window.
pub fn in_window(gsu: &Gsu, addr: u16) -> bool {
    usize::from(addr.wrapping_sub(gsu.cbr)) < CACHE_SIZE
}

/// A block's key: the address of its first instruction, the prefixes in effect there and the
/// mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GsuKey {
    pub addr: u16,
    pub prefix: Prefix,
    pub mode: Mode,
}

impl GsuKey {
    /// The key of the instruction in `gsu`'s pipeline, between two instructions.
    pub fn of(gsu: &Gsu) -> Self {
        let addr = gsu.r[15].wrapping_sub(1);
        Self { addr, prefix: Prefix::of(gsu), mode: Mode::of(gsu, addr) }
    }

    /// The key as a number, a different one for each key: the address in bits 0-15, the
    /// prefixes in bits 16-26, the mode in bits 27-41.
    pub fn packed(self) -> u64 {
        let (p, m) = (self.prefix, self.mode);
        u64::from(self.addr)
            | u64::from(p.alt) << 16
            | u64::from(p.b) << 18
            | u64::from(p.sreg) << 19
            | u64::from(p.dreg) << 23
            | u64::from(m.mc1) << 27
            | u64::from(m.fast_clock) << 28
            | u64::from(m.fast_multiplier) << 29
            | u64::from(m.rom) << 30
            | u64::from(m.inside) << 31
            | u64::from(m.pbr) << 32
            | u64::from(m.fills) << 40
            | u64::from(m.refill) << 41
    }
}

impl std::hash::Hash for GsuKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.packed());
    }
}

/// An instruction of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub addr: u16,
    pub op: u8,
    /// The prefixes as it starts.
    pub prefix: Prefix,
    /// Its operand bytes, if any: a branch's offset, IBT's, LMS's and SMS's byte, IWT's, LM's
    /// and SM's word.
    pub operand: [u8; 2],
    pub len: u8,
}

/// Where an instruction leaves the code that follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// It goes on with the next instruction.
    Next,
    /// A branch to `target`, always or if its condition holds, after the next instruction.
    Branch { target: u16, always: bool },
    /// LOOP: a jump to R13 if R12 is not zero once decreased, after the next instruction.
    Loop,
    /// It writes R15: a jump, after the next instruction, to the value written, which is
    /// `target` if known.
    Jump { target: Option<u16> },
    /// The interpreter runs it (CACHE, LJMP), and compiled code stops after it. (Blocks end
    /// before STOP.)
    Interpreted,
}

impl Insn {
    fn alt1(&self) -> bool {
        self.prefix.alt & 1 != 0
    }

    /// The register that the instruction writes as its result, if any.
    pub fn dest(&self) -> Option<u8> {
        let (op, alt, n, p) = (self.op, self.prefix.alt, self.op & 15, self.prefix);
        match op {
            0x10..=0x1F if p.b => Some(n),
            0x60..=0x6F if alt == 3 => None,
            0x03 | 0x04 | 0x4D | 0x4F | 0x50..=0x6F | 0x70..=0x8F | 0x95..=0x97 | 0x9E | 0x9F | 0xC0..=0xCF => {
                Some(p.dreg)
            }
            0x40..=0x4B | 0xEF => Some(p.dreg),
            0x4C if self.alt1() => Some(p.dreg),
            0xB0..=0xBF if p.b => Some(p.dreg),
            0xA0..=0xAF | 0xF0..=0xFF if alt != 2 => Some(n),
            0xD0..=0xDE | 0xE0..=0xEE => Some(n),
            _ => None,
        }
    }

    /// Whether the instruction writes register `n`.
    pub fn writes(&self, n: u8) -> bool {
        let too = match self.op {
            // LINK.
            0x91..=0x94 => 11,
            // LOOP.
            0x3C => 12,
            // LMULT.
            0x9F if self.alt1() => 4,
            // PLOT.
            0x4C if !self.alt1() => 1,
            _ => return self.dest() == Some(n),
        };
        n == too || self.dest() == Some(n)
    }

    /// Whether the instruction reads R15, whose value is the address after its first byte
    /// (but the jump's target in the instruction after a jump).
    pub fn reads_r15(&self) -> bool {
        let (op, alt, n, p) = (self.op, self.prefix.alt, self.op & 15, self.prefix);
        let uses_n = match op {
            0x30..=0x3B | 0x40..=0x4B => true,
            0x50..=0x5F | 0x71..=0x8F | 0xC1..=0xCF => alt & 2 == 0,
            0x60..=0x6F => alt != 2,
            0xA0..=0xAF | 0xF0..=0xFF => alt == 2,
            0xB0..=0xBF => p.b,
            // INC and DEC reach R14 at most, JMP R8-R13.
            _ => false,
        };
        let uses_s = match op {
            0x03 | 0x04 | 0x30..=0x3B | 0x4D..=0x6F | 0x71..=0x8F | 0x90 | 0x95..=0x97 | 0x9E | 0x9F => true,
            0xC0..=0xCF => true,
            0x10..=0x1F => p.b,
            0x98..=0x9D => alt & 1 != 0,
            0xDF => alt >= 2,
            0xEF => alt == 1 || alt == 2,
            _ => false,
        };
        (uses_n && n == 15) || (uses_s && p.sreg == 15) || matches!(op, 0x91..=0x94)
    }

    /// Where the instruction leaves the code after it.
    pub fn flow(&self) -> Flow {
        let (op, alt, n) = (self.op, self.prefix.alt, self.op & 15);
        match op {
            0x00 | 0x02 => return Flow::Interpreted,
            0x98..=0x9D if self.alt1() => return Flow::Interpreted,
            0x05..=0x0F => {
                let target = self.addr.wrapping_add(2).wrapping_add(self.operand[0] as i8 as u16);
                return Flow::Branch { target, always: op == 0x05 };
            }
            0x3C => return Flow::Loop,
            0x98..=0x9D => return Flow::Jump { target: None },
            0xA0..=0xAF if alt == 0 && n == 15 => {
                return Flow::Jump { target: Some(self.operand[0] as i8 as u16) };
            }
            0xF0..=0xFF if alt == 0 && n == 15 => {
                return Flow::Jump { target: Some(u16::from_le_bytes(self.operand)) };
            }
            _ => {}
        }
        match self.dest() {
            Some(15) => Flow::Jump { target: None },
            _ => Flow::Next,
        }
    }

    /// Whether the instruction may be the one after a jump, run before the jump's target:
    /// a byte long, of a flow that goes on, reading no R15 (which is the target there).
    pub fn fits_delay_slot(&self) -> bool {
        self.len == 1 && self.flow() == Flow::Next && !self.reads_r15()
    }
}

/// The bytes of instruction `op`: 2 for the branches and IBT, LMS and SMS, 3 for IWT, LM and
/// SM.
pub fn insn_len(op: u8) -> u8 {
    match op {
        0x05..=0x0F | 0xA0..=0xAF => 2,
        0xF0..=0xFF => 3,
        _ => 1,
    }
}

/// How a block ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlockEnd {
    /// Its last instruction jumps or stops compiled code.
    #[default]
    Control,
    /// It goes on at `addr` with the prefixes `prefix`, in another block.
    Next(u16, Prefix),
    /// It leaves the instruction at `addr`, with the prefixes `prefix`, to the interpreter:
    /// the block may not read its next byte.
    Interpret(u16, Prefix),
    /// In code in ROM, the interpreter's read reads the next byte of its last instruction,
    /// which goes on, at `addr`, where the prefixes are `prefix`: a byte across the edge of
    /// the cache's window, or in it the first of a line, which the cache may hold or not. The
    /// block of where it came from goes on.
    Read(u16, Prefix),
}

/// A block of instructions: those that run one after the other, the branches among them
/// leaving it where they jump.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Block {
    pub key: GsuKey,
    pub insns: Vec<Insn>,
    /// The bytes that its instructions read, from `key.addr` on, as it was compiled from them.
    pub bytes: Vec<u8>,
    /// The instruction after each jump of the block (`None` where it is not compiled, and
    /// the jump leaves it to the interpreter), by the index of the jump.
    pub delay: Vec<Option<Insn>>,
    /// Where each stretch of the block that runs from its start or from a branch not taken
    /// starts: the index of its first instruction, and the address of the first byte it reads
    /// that the stretch before did not (the next byte read is the instruction's own after a
    /// branch). Its bytes run to the next stretch's (or the block's last byte read), and are
    /// checked as it starts: bytes that a branch jumps over are not loaded until they run. In
    /// the cache's window, a stretch starts too with the instruction whose step reads the
    /// first byte of a line itself (in code in ROM, in its operands), which may be loaded or
    /// not: the GSU-2 loads the bytes of a line as it runs them, and the rest of the line as a
    /// jump leaves it, so that the line after one that a loop has loaded is often not loaded.
    pub stretches: Vec<(usize, u16)>,
    pub end: BlockEnd,
}

impl Block {
    /// The value that the instructions before the one at `index` leave in register `n`, if they
    /// set it to one that their bytes tell.
    pub fn known(&self, index: usize, n: u8) -> Option<u16> {
        let last = self.insns[..index].iter().rposition(|insn| insn.writes(n))?;
        let insn = &self.insns[last];
        match (insn.op, insn.prefix.alt) {
            (0xF0..=0xFF, 0) => Some(u16::from_le_bytes(insn.operand)),
            (0xA0..=0xAF, 0) => Some(insn.operand[0] as i8 as u16),
            // MOVE, often of R15 to R13 before a LOOP.
            (0x10..=0x1F, _) if insn.prefix.b => match insn.prefix.sreg {
                15 => Some(insn.addr.wrapping_add(1)),
                s => self.known(last, s),
            },
            _ => None,
        }
    }
}

/// Decode the block of `key` into `block`, in place of what it held, whose buffers it keeps;
/// the block's bytes are given by `byte` (`None` for those that the block may not read: out of
/// the cache's window, or on the other side of its edge for code in ROM). It is empty if its
/// first instruction is not compiled.
pub fn decode_block(block: &mut Block, key: GsuKey, mut byte: impl FnMut(u16) -> Option<u8>) {
    let start = key.addr;
    let (mut addr, mut prefix) = (start, key.prefix);
    block.key = key;
    block.insns.clear();
    block.bytes.clear();
    block.delay.clear();
    block.stretches.clear();
    block.stretches.push((0, start));
    let bytes = &mut block.bytes;
    // Read the bytes from `start` up to `last`: false if the block may not read one.
    let mut read = |bytes: &mut Vec<u8>, last: u16| -> bool {
        while bytes.len() <= usize::from(last - start) {
            match byte(start + bytes.len() as u16) {
                Some(b) => bytes.push(b),
                None => return false,
            }
        }
        true
    };
    if !read(bytes, start) {
        block.end = BlockEnd::Interpret(start, prefix);
        return;
    }
    block.end = loop {
        let op = bytes[usize::from(addr - start)];
        let len = insn_len(op);
        // The instruction's step reads its operands and the byte after them. Code that runs
        // across $FFFF, where R15 wraps, is the interpreter's.
        let Some(next) = addr.checked_add(u16::from(len)).filter(|&n| n < u16::MAX) else {
            break BlockEnd::Interpret(addr, prefix);
        };
        if block.insns.len() >= MAX_INSNS || next - start >= MAX_BYTES {
            break BlockEnd::Next(addr, prefix);
        }
        if !read(bytes, next - 1) {
            break BlockEnd::Interpret(addr, prefix);
        }
        // STOP is the interpreter's step, which a run can stop before ([`Gsu::run_before_stop`]).
        if op == 0x00 {
            break BlockEnd::Interpret(addr, prefix);
        }
        let at = usize::from(addr - start);
        let mut operand = [0; 2];
        operand[..usize::from(len) - 1].copy_from_slice(&bytes[at + 1..at + usize::from(len)]);
        let insn = Insn { addr, op, prefix, operand, len };
        let after = prefix.after(op);
        let flow = insn.flow();
        // In code in ROM, the interpreter's read reads the next byte of an instruction that
        // goes on where it lies across the edge of the cache's window, or in the window starts
        // a line.
        let across = !read(bytes, next);
        let read_next = key.mode.rom && flow == Flow::Next && (across || key.mode.inside && next & 15 == 0);
        if across && !read_next {
            break BlockEnd::Interpret(addr, prefix);
        }
        // The bytes that the block reads in the step, the first of a line among them starting
        // a stretch in the cache's window.
        let last = len - u8::from(read_next);
        if (!key.mode.rom || key.mode.inside)
            && (1..=last).any(|k| (addr + u16::from(k)) & 15 == 0)
            && block.stretches.last().is_some_and(|&(i, _)| i != block.insns.len())
        {
            block.stretches.push((block.insns.len(), addr + 1));
        }
        block.insns.push(insn);
        if read_next {
            bytes.truncate(usize::from(next - start));
            // After a branch, whose step read the instruction, its stretch has no bytes of
            // its own to check.
            if block.stretches.last().is_some_and(|&(_, first)| first == next) {
                block.stretches.pop();
            }
            block.delay.push(None);
            break BlockEnd::Read(next, after);
        }
        // The instruction after a jump, which runs before its target.
        let d = bytes[usize::from(next - start)];
        let slot = Insn { addr: next, op: d, prefix: after, operand: [0; 2], len: insn_len(d) };
        block.delay.push(match flow {
            Flow::Next | Flow::Interpreted => None,
            _ => slot.fits_delay_slot().then_some(slot),
        });
        match flow {
            Flow::Interpreted | Flow::Branch { always: true, .. } | Flow::Jump { .. } => break BlockEnd::Control,
            Flow::Branch { .. } | Flow::Loop => block.stretches.push((block.insns.len(), next + 1)),
            Flow::Next => {}
        }
        (addr, prefix) = (next, after);
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_that_differ_in_a_mode_bit_pack_differently() {
        let mode = Mode {
            mc1: true,
            fast_clock: false,
            fast_multiplier: false,
            rom: true,
            inside: true,
            fills: false,
            pbr: 0x01,
            refill: false,
        };
        let key = GsuKey { addr: 0x8000, prefix: Prefix::default(), mode };
        let others = [
            Mode { mc1: false, ..mode },
            Mode { fast_clock: true, ..mode },
            Mode { fast_multiplier: true, ..mode },
            Mode { rom: false, ..mode },
            Mode { inside: false, ..mode },
            Mode { fills: true, ..mode },
            Mode { refill: true, ..mode },
            // A bank of the mirrors of ROM above $80.
            Mode { pbr: 0x81, ..mode },
            Mode { pbr: 0x81, fills: true, ..mode },
        ];
        let mut packed: Vec<u64> = others.iter().map(|&mode| GsuKey { mode, ..key }.packed()).collect();
        packed.push(key.packed());
        packed.sort_unstable();
        packed.dedup();
        assert_eq!(packed.len(), others.len() + 1);
    }

    #[test]
    fn a_block_knows_what_its_bytes_put_in_registers() {
        // IWT R1, #$1234; MOVE R2, R1; MOVE R13, R15; INC R1; IBT R3, #-2; LOOP; NOP.
        let code = [0xF1, 0x34, 0x12, 0x21, 0x12, 0x2F, 0x1D, 0xD1, 0xA3, 0xFE, 0x3C, 0x01];
        let mut block = Block::default();
        decode_block(&mut block, GsuKey { addr: 0x8000, ..GsuKey::default() }, |addr| {
            code.get(usize::from(addr - 0x8000)).copied()
        });
        let at = |op| block.insns.iter().position(|insn| insn.op == op).unwrap();
        let end = at(0x3C);
        let known = [(1, None), (2, Some(0x1234)), (3, Some(0xFFFE)), (4, None), (13, Some(0x8007))];
        for (n, value) in known {
            assert_eq!(block.known(end, n), value, "R{n} before LOOP");
        }
        assert_eq!(block.known(at(0xD1), 1), Some(0x1234), "R1 before INC R1");
        assert_eq!(block.known(end, 12), None);
        assert_eq!(block.known(0, 1), None, "R1 as the block starts");
    }

    #[test]
    fn a_block_decoded_in_place_of_another_keeps_nothing_of_it() {
        // INC R0, BEQ, a NOP after it, IWT R15, a NOP after it; and INC R1, STOP.
        let programs: [&[u8]; 2] = [&[0xD0, 0x09, 0x10, 0x01, 0xFF, 0x00, 0x90, 0x01], &[0xD1, 0x00, 0x00]];
        let decode = |block: &mut Block, code: &[u8]| {
            let key = GsuKey { addr: 0x0002, ..GsuKey::default() };
            decode_block(block, key, |addr| code.get(usize::from(addr - 2)).copied());
        };
        let mut block = Block::default();
        for code in [programs[0], programs[1], programs[0]] {
            let mut alone = Block::default();
            decode(&mut alone, code);
            decode(&mut block, code);
            assert_eq!(block, alone);
            assert_eq!(block.insns.len(), if code == programs[0] { 4 } else { 1 });
        }
    }
}
