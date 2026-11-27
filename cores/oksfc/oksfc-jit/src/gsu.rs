//! The Super FX's GSU compiled: blocks of its code in the cache, run where
//! [`Gsu::compiled_may_run`] allows, the interpreter running the rest. [`decode_block`] says
//! what a block holds.
//!
//! Code is compiled only as it runs from the cache: code read from ROM or RAM, or loaded into
//! the cache as it runs, is the interpreter's. A block runs only while its bytes are in the
//! cache's window, loaded and as they were compiled, which it checks as it starts for those up
//! to its first conditional branch, and after each such branch not taken for those up to the
//! next (the GSU-2 loads only the bytes it runs, so the code past a branch is often not there
//! yet): every byte of code it reads then comes from the cache at a cycle's cost, as the
//! interpreter would read it. It starts right after the instruction before it (no jump left a
//! byte of its target to be read). It is compiled from the bytes that the cache holds or will
//! hold once they are loaded, so that it runs as soon as they are.
//!
//! Keys hold what the compiled code takes as known besides its bytes: the prefixes in effect
//! as it starts, the chip's version, its clock's speed and its multiplier's.

use oksfc_core::gsu::{Gsu, MC1, sfr};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mode {
    pub mc1: bool,
    /// CLSR: the GSU runs at 21 MHz.
    pub fast_clock: bool,
    /// CFGR's MS0: the multiplier's fast mode (which the MC1 does not have).
    pub fast_multiplier: bool,
}

impl Mode {
    pub fn of(gsu: &Gsu) -> Self {
        Self { mc1: gsu.version == MC1, fast_clock: gsu.clsr & 1 != 0, fast_multiplier: gsu.cfgr & 0x20 != 0 }
    }
}

/// A block's key: the address of its first instruction, the prefixes in effect there and the
/// mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GsuKey {
    pub addr: u16,
    pub prefix: Prefix,
    pub mode: Mode,
}

impl GsuKey {
    /// The key of the instruction in `gsu`'s pipeline, between two instructions.
    pub fn of(gsu: &Gsu) -> Self {
        Self { addr: gsu.r[15].wrapping_sub(1), prefix: Prefix::of(gsu), mode: Mode::of(gsu) }
    }

    /// The key as a number, a different one for each key: the address in bits 0-15, the
    /// prefixes in bits 16-26, the mode in bits 27-29.
    pub fn packed(self) -> u32 {
        let (p, m) = (self.prefix, self.mode);
        u32::from(self.addr)
            | u32::from(p.alt) << 16
            | u32::from(p.b) << 18
            | u32::from(p.sreg) << 19
            | u32::from(p.dreg) << 23
            | u32::from(m.mc1) << 27
            | u32::from(m.fast_clock) << 28
            | u32::from(m.fast_multiplier) << 29
    }
}

impl std::hash::Hash for GsuKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u32(self.packed());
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
    /// The interpreter runs it (STOP, CACHE, LJMP), and compiled code stops after it.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockEnd {
    /// Its last instruction jumps or stops compiled code.
    Control,
    /// It goes on at `addr` with the prefixes `prefix`, in another block.
    Next(u16, Prefix),
    /// It leaves the instruction at `addr`, with the prefixes `prefix`, to the interpreter:
    /// its next byte is not in the cache's window.
    Interpret(u16, Prefix),
}

/// A block of instructions: those that run one after the other, the branches among them
/// leaving it where they jump.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// checked as it starts: bytes that a branch jumps over are not loaded until they run.
    pub stretches: Vec<(usize, u16)>,
    pub end: BlockEnd,
}

/// Decode the block of `key`, its bytes given by `byte` (`None` for those out of the cache's
/// window). It is empty if its first instruction is not compiled.
pub fn decode_block(key: GsuKey, mut byte: impl FnMut(u16) -> Option<u8>) -> Block {
    let start = key.addr;
    let (mut addr, mut prefix) = (start, key.prefix);
    let mut block = Block {
        key,
        insns: Vec::new(),
        bytes: Vec::new(),
        delay: Vec::new(),
        stretches: vec![(0, start)],
        end: BlockEnd::Control,
    };
    let bytes = &mut block.bytes;
    // Read the bytes from `start` up to `last`: false if one is out of the window.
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
        return block;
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
        if !read(bytes, next) {
            break BlockEnd::Interpret(addr, prefix);
        }
        let at = usize::from(addr - start);
        let mut operand = [0; 2];
        operand[..usize::from(len) - 1].copy_from_slice(&bytes[at + 1..at + usize::from(len)]);
        let insn = Insn { addr, op, prefix, operand, len };
        let after = prefix.after(op);
        let flow = insn.flow();
        block.insns.push(insn);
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
    block
}
