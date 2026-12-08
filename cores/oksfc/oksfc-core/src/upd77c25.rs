//! The NEC µPD77C25: the digital signal processor of the DSP-1 cartridges (and of the DSP-1A,
//! DSP-1B, DSP-2, DSP-3 and DSP-4, the same chip with other firmware), which runs the firmware
//! in its mask ROM: a program of 2048 words of 24 bits and 1024 words of data of 16 bits, with
//! 256 words of RAM. It has two accumulators of 16 bits with flags of their own, a multiplier
//! whose product of K and L is there after every instruction, and talks with the S-CPU through
//! DR, a data register of 8 or 16 bits, and SR, its status register ([`Upd77c25::read`],
//! [`Upd77c25::write`]).
//!
//! Every instruction takes a cycle of the chip's clock: on SNES boards an oscillator of its
//! own, not the console's ([`crate::clock`]). The chip runs behind the S-CPU and catches up
//! with it as the S-CPU reaches DR or SR ([`Upd77c25::run_until`]): nothing else on the
//! console sees it, nor does it see anything else.
//!
//! The serial ports, the interrupt input and the DMA request are not connected on SNES
//! boards: the serial inputs stay 0, their acknowledges never come and no interrupt is taken.
//!
//! Reference: fullsnes ("SNES Cart DSP-n/ST010/ST011 - NEC uPD77C25"), for the registers, the
//! instructions, their flags and the dumps of the ROMs. It leaves open what this does as
//! follows: the stack of 4 levels wraps around; an instruction that both moves to DP or RP
//! and changes it otherwise keeps the moved value; branch codes it does not list are not
//! taken.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::savestate::words;

/// Words of the program ROM, of 24 bits.
pub const PROGRAM_WORDS: usize = 2048;
/// Words of the data ROM.
pub const DATA_WORDS: usize = 1024;
/// Words of RAM.
pub const RAM_WORDS: usize = 256;
/// Levels of the stack of return addresses.
const STACK: usize = 4;
/// Bits of PC and RP.
const PC_MASK: u16 = PROGRAM_WORDS as u16 - 1;
const RP_MASK: u16 = DATA_WORDS as u16 - 1;

/// Bits of SR.
pub mod sr {
    /// The chip requests a transfer through DR: it has read DR (the S-CPU is to write the next
    /// value) or written it (the S-CPU is to read it). The S-CPU's access clears it.
    pub const RQM: u16 = 0x8000;
    /// User flags, which the S-CPU reads.
    pub const USF1: u16 = 0x4000;
    pub const USF0: u16 = 0x2000;
    /// In DR's 16-bit mode, the S-CPU has moved the low byte and the high one is to come.
    pub const DRS: u16 = 0x1000;
    pub const DMA: u16 = 0x0800;
    /// DR is 8 bits wide (the low byte), else 16.
    pub const DRC: u16 = 0x0400;
    /// The serial output's and input's widths.
    pub const SOC: u16 = 0x0200;
    pub const SIC: u16 = 0x0100;
    /// Interrupts enabled.
    pub const EI: u16 = 0x0080;
    /// The output pins.
    pub const P1: u16 = 0x0002;
    pub const P0: u16 = 0x0001;
    /// The bits that the chip's moves to SR change: not RQM and DRS, which the transfers
    /// through DR set and clear, nor the reserved bits 2-6.
    pub const WRITABLE: u16 = !(RQM | DRS | 0x007C);
}

/// The fields of the instructions, as they encode them (fullsnes, "uPD77C25 Opcode
/// Encoding"), and encoders, for tests and tools.
pub mod asm {
    /// Registers that a move reads (SRC, bits 4-7 of an ALU instruction).
    pub mod src {
        pub const TRB: u32 = 0x0;
        pub const A: u32 = 0x1;
        pub const B: u32 = 0x2;
        pub const TR: u32 = 0x3;
        pub const DP: u32 = 0x4;
        pub const RP: u32 = 0x5;
        /// The data ROM at RP.
        pub const RO: u32 = 0x6;
        /// $8000 minus flag A's S1: after an overflow, the value to saturate to.
        pub const SGN: u32 = 0x7;
        /// DR, setting RQM.
        pub const DR: u32 = 0x8;
        /// DR, leaving RQM alone.
        pub const DRNF: u32 = 0x9;
        pub const SR: u32 = 0xA;
        /// The serial input, most and least significant bit first.
        pub const SIM: u32 = 0xB;
        pub const SIL: u32 = 0xC;
        pub const K: u32 = 0xD;
        pub const L: u32 = 0xE;
        /// RAM at DP.
        pub const MEM: u32 = 0xF;
    }

    /// Registers that a move or a load writes (DST, bits 0-3).
    pub mod dst {
        pub const NON: u32 = 0x0;
        pub const A: u32 = 0x1;
        pub const B: u32 = 0x2;
        pub const TR: u32 = 0x3;
        pub const DP: u32 = 0x4;
        pub const RP: u32 = 0x5;
        /// DR, setting RQM.
        pub const DR: u32 = 0x6;
        pub const SR: u32 = 0x7;
        /// The serial output, least and most significant bit first.
        pub const SOL: u32 = 0x8;
        pub const SOM: u32 = 0x9;
        pub const K: u32 = 0xA;
        /// K, and L from the data ROM at RP.
        pub const KLR: u32 = 0xB;
        /// L, and K from RAM at DP with bit 6 set.
        pub const KLM: u32 = 0xC;
        pub const L: u32 = 0xD;
        pub const TRB: u32 = 0xE;
        /// RAM at DP.
        pub const MEM: u32 = 0xF;
    }

    /// Operations of the ALU (bits 16-19).
    pub mod alu {
        pub const NOP: u32 = 0x0;
        pub const OR: u32 = 0x1;
        pub const AND: u32 = 0x2;
        pub const XOR: u32 = 0x3;
        pub const SUB: u32 = 0x4;
        pub const ADD: u32 = 0x5;
        /// Subtract and add with the other accumulator's carry.
        pub const SBB: u32 = 0x6;
        pub const ADC: u32 = 0x7;
        pub const DEC: u32 = 0x8;
        pub const INC: u32 = 0x9;
        /// Complement.
        pub const CMP: u32 = 0xA;
        /// Shift right by one, keeping the sign.
        pub const SHR1: u32 = 0xB;
        /// Shift left by one, the other accumulator's carry coming in.
        pub const SHL1: u32 = 0xC;
        /// Shift left by two and four, ones coming in.
        pub const SHL2: u32 = 0xD;
        pub const SHL4: u32 = 0xE;
        /// Swap the bytes.
        pub const XCHG: u32 = 0xF;
    }

    /// The ALU's other operand (P, bits 20-21).
    pub mod p {
        /// RAM at DP.
        pub const RAM: u32 = 0;
        /// The value that the instruction moves.
        pub const IDB: u32 = 1;
        /// The high and the low word of the product K × L × 2.
        pub const M: u32 = 2;
        pub const N: u32 = 3;
    }

    /// Branch codes of the jumps (BRCH, bits 13-21).
    pub mod brch {
        pub const JMP: u32 = 0x100;
        pub const CALL: u32 = 0x140;
        /// Carry, zero, overflow 0 and 1, sign 0 and 1 of A clear: the other conditions on
        /// flags are these plus 2 for the flag set, plus 4 for B's flags.
        pub const JNCA: u32 = 0x080;
        pub const JNZA: u32 = 0x088;
        pub const JNOVA0: u32 = 0x090;
        pub const JNOVA1: u32 = 0x098;
        pub const JNSA0: u32 = 0x0A0;
        pub const JNSA1: u32 = 0x0A8;
        /// The low 4 bits of DP are 0, not 0, $F, not $F.
        pub const JDPL0: u32 = 0x0B0;
        pub const JDPLN0: u32 = 0x0B1;
        pub const JDPLF: u32 = 0x0B2;
        pub const JDPLNF: u32 = 0x0B3;
        /// The serial input's and output's acknowledge clear and set.
        pub const JNSIAK: u32 = 0x0B4;
        pub const JSIAK: u32 = 0x0B6;
        pub const JNSOAK: u32 = 0x0B8;
        pub const JSOAK: u32 = 0x0BA;
        /// RQM clear and set.
        pub const JNRQM: u32 = 0x0BC;
        pub const JRQM: u32 = 0x0BE;
    }

    /// The ALU instruction that does `alu` on accumulator A (or B with `acc_b`) with operand
    /// `p` while it moves `src` to `dst`; [`return_after`] and [`modify`] add to it.
    pub fn op(alu: u32, p: u32, acc_b: bool, src: u32, dst: u32) -> u32 {
        p << 20 | alu << 16 | u32::from(acc_b) << 15 | src << 4 | dst
    }

    /// A move of `src` to `dst`, with no ALU operation.
    pub fn mov(src: u32, dst: u32) -> u32 {
        op(alu::NOP, 0, false, src, dst)
    }

    /// The ALU instruction `op`, returning from a call after it (RT).
    pub fn return_after(op: u32) -> u32 {
        op | 1 << 22
    }

    /// The ALU instruction `op`, which also changes the low 4 bits of DP (`dpl`: 1 increments
    /// them, 2 decrements them, 3 clears them), flips the high 4 with `dph` and with
    /// `rp_down` decrements RP.
    pub fn modify(op: u32, dpl: u32, dph: u32, rp_down: bool) -> u32 {
        op | dpl << 13 | dph << 9 | u32::from(rp_down) << 8
    }

    /// The jump of branch code `brch` to `to`.
    pub fn jp(brch: u32, to: u16) -> u32 {
        0x80_0000 | brch << 13 | u32::from(to) << 2
    }

    /// The load of `value` into `dst`.
    pub fn ld(value: u16, dst: u32) -> u32 {
        0xC0_0000 | u32::from(value) << 6 | dst
    }
}

use asm::{alu, brch, dst, p, src};

/// The two registers that the S-CPU reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Port {
    /// DR.
    Data,
    /// SR, of which the S-CPU reads the high byte.
    Status,
}

/// What the firmware's dumps hold.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FirmwareError {
    #[error(
        "{0} bytes, where a µPD77C25's firmware has 8 KiB (6 KiB of program, then 2 KiB of data), or 10 KiB \
         with each word of program padded to 4 bytes"
    )]
    Size(usize),
    #[error("a program of {0} bytes and data of {1}, where a µPD77C25 has 6 KiB of program and 2 KiB of data")]
    PartSizes(usize, usize),
}

/// The chip's program and data ROMs.
#[derive(Clone, PartialEq, Eq)]
pub struct Firmware {
    pub program: Box<[u32; PROGRAM_WORDS]>,
    pub data: Box<[u16; DATA_WORDS]>,
}

impl fmt::Debug for Firmware {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Firmware").finish_non_exhaustive()
    }
}

impl Firmware {
    /// Bytes of a dump of the program ROM and of the data ROM.
    pub const PROGRAM_BYTES: usize = PROGRAM_WORDS * 3;
    pub const DATA_BYTES: usize = DATA_WORDS * 2;
    /// Bytes of a dump of both, and of one whose words of program have 4 bytes.
    pub const IMAGE_BYTES: usize = Self::PROGRAM_BYTES + Self::DATA_BYTES;
    pub const PADDED_BYTES: usize = PROGRAM_WORDS * 4 + Self::DATA_BYTES;

    /// ROMs that start with `program` and `data`, zeros after.
    pub fn new(program: &[u32], data: &[u16]) -> Self {
        let mut fw = Self { program: Box::new([0; PROGRAM_WORDS]), data: Box::new([0; DATA_WORDS]) };
        fw.program[..program.len()].copy_from_slice(program);
        fw.data[..data.len()].copy_from_slice(data);
        fw
    }

    /// The ROMs from a dump of both, the program first: of 8 KiB, with the words of either
    /// byte order ([`Firmware::from_parts`]), or of 10 KiB, the oldest kind, big-endian with
    /// a byte of $FF after each word of program.
    pub fn from_image(image: &[u8]) -> Result<Self, FirmwareError> {
        match image.len() {
            Self::IMAGE_BYTES => Self::from_parts(&image[..Self::PROGRAM_BYTES], &image[Self::PROGRAM_BYTES..]),
            Self::PADDED_BYTES => {
                let (program, data) = image.split_at(PROGRAM_WORDS * 4);
                let program = program.chunks_exact(4).map(|w| u32::from_be_bytes([0, w[0], w[1], w[2]]));
                let data = data.chunks_exact(2).map(|w| u16::from_be_bytes([w[0], w[1]]));
                Ok(Self::new(&program.collect::<Vec<_>>(), &data.collect::<Vec<_>>()))
            }
            n => Err(FirmwareError::Size(n)),
        }
    }

    /// The ROMs from dumps of each. Their words are big-endian if one of the first four words
    /// of program reads so as a jump to itself while RQM is set, with which every firmware
    /// starts waiting for the S-CPU; else little-endian, the order of the newer dumps.
    pub fn from_parts(program: &[u8], data: &[u8]) -> Result<Self, FirmwareError> {
        if program.len() != Self::PROGRAM_BYTES || data.len() != Self::DATA_BYTES {
            return Err(FirmwareError::PartSizes(program.len(), data.len()));
        }
        let wait = |at: u16| asm::jp(brch::JRQM, at);
        let big = program
            .chunks_exact(3)
            .take(4)
            .zip(0..)
            .any(|(w, at)| u32::from_be_bytes([0, w[0], w[1], w[2]]) == wait(at));
        let program: Vec<u32> = program
            .chunks_exact(3)
            .map(|w| {
                if big { u32::from_be_bytes([0, w[0], w[1], w[2]]) } else { u32::from_le_bytes([w[0], w[1], w[2], 0]) }
            })
            .collect();
        let data: Vec<u16> = data
            .chunks_exact(2)
            .map(|w| if big { u16::from_be_bytes([w[0], w[1]]) } else { u16::from_le_bytes([w[0], w[1]]) })
            .collect();
        Ok(Self::new(&program, &data))
    }
}

/// The flags of an accumulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Flags {
    /// S0: bit 15 of the result.
    pub s0: bool,
    /// S1: bit 15 of the result of the last logical operation or shift, or of the last
    /// addition or subtraction that overflowed; SGN saturates to it.
    pub s1: bool,
    pub z: bool,
    /// The carry, or the borrow of a subtraction.
    pub c: bool,
    /// OV0: the last addition or subtraction overflowed.
    pub ov0: bool,
    /// OV1: the additions and subtractions since the last logical operation or shift
    /// overflowed an odd number of times.
    pub ov1: bool,
}

/// The chip's registers and RAM, and the time it has run to: what a save state keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Regs {
    /// Cycles of the chip's clock since power-on that it has run to.
    pub cycles: u64,
    /// The next instruction's address (11 bits).
    pub pc: u16,
    /// The return addresses, and the level of the next.
    pub stack: [u16; STACK],
    pub sp: u8,
    /// The pointers into the data ROM (10 bits) and into RAM.
    pub rp: u16,
    pub dp: u8,
    /// The accumulators and their flags.
    pub a: u16,
    pub b: u16,
    pub flags: [Flags; 2],
    /// The multiplier's operands.
    pub k: u16,
    pub l: u16,
    /// Temporaries.
    pub tr: u16,
    pub trb: u16,
    pub sr: u16,
    pub dr: u16,
    /// The serial input and output.
    pub si: u16,
    pub so: u16,
    #[serde(with = "words")]
    pub ram: Box<[u16; RAM_WORDS]>,
}

/// The chip with its firmware.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upd77c25 {
    pub r: Regs,
    firmware: Firmware,
}

impl Upd77c25 {
    /// The chip at power-on, as it comes out of reset, with its registers and RAM clear.
    pub fn new(firmware: Firmware) -> Self {
        let r = Regs {
            cycles: 0,
            pc: 0,
            stack: [0; STACK],
            sp: 0,
            rp: 0,
            dp: 0,
            a: 0,
            b: 0,
            flags: [Flags::default(); 2],
            k: 0,
            l: 0,
            tr: 0,
            trb: 0,
            sr: 0,
            dr: 0,
            si: 0,
            so: 0,
            ram: Box::new([0; RAM_WORDS]),
        };
        let mut chip = Self { r, firmware };
        chip.reset();
        chip
    }

    pub fn firmware(&self) -> &Firmware {
        &self.firmware
    }

    /// The reset input: the program starts again at 0 with the flags and SR clear and RP at
    /// the data ROM's end; the other registers and RAM keep what they hold.
    pub fn reset(&mut self) {
        let r = &mut self.r;
        (r.pc, r.flags, r.sr, r.rp) = (0, [Flags::default(); 2], 0, RP_MASK);
    }

    /// Run instructions until the chip's clock reaches `cycles`. A jump to itself that is
    /// taken waits for what only the S-CPU changes (RQM), or for ever: the clock goes to
    /// `cycles` at once, as nothing else changes.
    pub fn run_until(&mut self, cycles: u64) {
        while self.r.cycles < cycles {
            let op = self.firmware.program[usize::from(self.r.pc)];
            let branch = (op >> 13) & 0x1FF;
            if op >> 22 == 2 && (op >> 2) & 0x7FF == u32::from(self.r.pc) && branch != brch::CALL && self.holds(branch)
            {
                self.r.cycles = cycles;
                break;
            }
            self.step();
        }
    }

    /// Run one instruction.
    pub fn step(&mut self) {
        let op = self.firmware.program[usize::from(self.r.pc)];
        self.r.pc = (self.r.pc + 1) & PC_MASK;
        match op >> 22 {
            0 | 1 => {
                self.alu(op);
                if op >> 22 == 1 {
                    self.r.sp = self.r.sp.wrapping_sub(1) % STACK as u8;
                    self.r.pc = self.r.stack[usize::from(self.r.sp)];
                }
            }
            2 => self.jump(op),
            _ => self.store(op & 0xF, (op >> 6) as u16),
        }
        self.r.cycles += 1;
    }

    /// The S-CPU reads DR or SR: of SR, the high byte; of DR, the low byte in its 8-bit mode,
    /// else the low byte and then the high one. The read that ends the transfer clears RQM.
    pub fn read(&mut self, port: Port) -> u8 {
        let r = &mut self.r;
        match port {
            Port::Status => (r.sr >> 8) as u8,
            Port::Data if r.sr & sr::DRC != 0 => {
                r.sr &= !sr::RQM;
                r.dr as u8
            }
            Port::Data if r.sr & sr::DRS == 0 => {
                r.sr |= sr::DRS;
                r.dr as u8
            }
            Port::Data => {
                r.sr &= !(sr::RQM | sr::DRS);
                (r.dr >> 8) as u8
            }
        }
    }

    /// The S-CPU writes DR (as it reads it, [`Upd77c25::read`]) or SR, which it cannot.
    pub fn write(&mut self, port: Port, value: u8) {
        let r = &mut self.r;
        match port {
            Port::Status => {}
            Port::Data if r.sr & sr::DRC != 0 => {
                r.dr = (r.dr & 0xFF00) | u16::from(value);
                r.sr &= !sr::RQM;
            }
            Port::Data if r.sr & sr::DRS == 0 => {
                r.dr = (r.dr & 0xFF00) | u16::from(value);
                r.sr |= sr::DRS;
            }
            Port::Data => {
                r.dr = u16::from(value) << 8 | (r.dr & 0x00FF);
                r.sr &= !(sr::RQM | sr::DRS);
            }
        }
    }

    /// The product K × L × 2 of the multiplier, as signed numbers: P's M is its high word, N
    /// its low.
    fn product(&self) -> u32 {
        ((i32::from(self.r.k as i16) * i32::from(self.r.l as i16)) as u32) << 1
    }

    /// An ALU instruction: it reads the source of its move, then the ALU works out its
    /// result, then the move writes its destination, then DP and RP change.
    fn alu(&mut self, op: u32) {
        let (source, dest) = ((op >> 4) & 0xF, op & 0xF);
        let idb = self.load(source);
        let function = (op >> 16) & 0xF;
        if function != alu::NOP {
            let operand = match (op >> 20) & 3 {
                p::RAM => self.r.ram[usize::from(self.r.dp)],
                p::IDB => idb,
                p::M => (self.product() >> 16) as u16,
                _ => self.product() as u16,
            };
            let acc = ((op >> 15) & 1) as usize;
            let q = if acc == 0 { self.r.a } else { self.r.b };
            let carry = self.r.flags[acc ^ 1].c;
            let (result, flags) = calculate(function, q, operand, carry, self.r.flags[acc]);
            *(if acc == 0 { &mut self.r.a } else { &mut self.r.b }) = result;
            self.r.flags[acc] = flags;
        }
        self.store(dest, idb);
        let r = &mut self.r;
        if dest != dst::DP {
            let low = match (op >> 13) & 3 {
                0 => r.dp,
                1 => r.dp.wrapping_add(1),
                2 => r.dp.wrapping_sub(1),
                _ => 0,
            };
            r.dp = (r.dp & 0xF0 | low & 0x0F) ^ ((op >> 9) as u8 & 0x0F) << 4;
        }
        if dest != dst::RP && op & 0x100 != 0 {
            r.rp = r.rp.wrapping_sub(1) & RP_MASK;
        }
    }

    /// The value of the register `source`, as a move reads it.
    fn load(&mut self, source: u32) -> u16 {
        let r = &mut self.r;
        match source {
            src::TRB => r.trb,
            src::A => r.a,
            src::B => r.b,
            src::TR => r.tr,
            src::DP => u16::from(r.dp),
            src::RP => r.rp,
            src::RO => self.firmware.data[usize::from(r.rp)],
            src::SGN => 0x8000 - u16::from(r.flags[0].s1),
            src::DR => {
                r.sr |= sr::RQM;
                r.dr
            }
            src::DRNF => r.dr,
            src::SR => r.sr,
            src::SIM | src::SIL => r.si,
            src::K => r.k,
            src::L => r.l,
            _ => r.ram[usize::from(r.dp)],
        }
    }

    /// Write `value` to the register `dest`, as a move or a load does.
    fn store(&mut self, dest: u32, value: u16) {
        let r = &mut self.r;
        match dest {
            dst::NON => {}
            dst::A => r.a = value,
            dst::B => r.b = value,
            dst::TR => r.tr = value,
            dst::DP => r.dp = value as u8,
            dst::RP => r.rp = value & RP_MASK,
            dst::DR => {
                r.dr = value;
                r.sr |= sr::RQM;
            }
            dst::SR => r.sr = (r.sr & !sr::WRITABLE) | (value & sr::WRITABLE),
            dst::SOL | dst::SOM => r.so = value,
            dst::K => r.k = value,
            dst::KLR => (r.k, r.l) = (value, self.firmware.data[usize::from(r.rp)]),
            dst::KLM => (r.l, r.k) = (value, r.ram[usize::from(r.dp | 0x40)]),
            dst::L => r.l = value,
            dst::TRB => r.trb = value,
            _ => r.ram[usize::from(r.dp)] = value,
        }
    }

    fn jump(&mut self, op: u32) {
        let branch = (op >> 13) & 0x1FF;
        let to = ((op >> 2) & 0x7FF) as u16;
        if branch == brch::CALL {
            let r = &mut self.r;
            r.stack[usize::from(r.sp)] = r.pc;
            r.sp = (r.sp + 1) % STACK as u8;
            r.pc = to;
        } else if self.holds(branch) {
            self.r.pc = to;
        }
    }

    /// Whether a jump with branch code `branch` (not a call) is taken.
    fn holds(&self, branch: u32) -> bool {
        let r = &self.r;
        match branch {
            brch::JMP => true,
            0x080..=0x0AF if branch & 1 == 0 => {
                let f = r.flags[((branch >> 2) & 1) as usize];
                let flag = match (branch >> 3) & 7 {
                    0 => f.c,
                    1 => f.z,
                    2 => f.ov0,
                    3 => f.ov1,
                    4 => f.s0,
                    _ => f.s1,
                };
                flag == (branch & 2 != 0)
            }
            brch::JDPL0 => r.dp & 0x0F == 0,
            brch::JDPLN0 => r.dp & 0x0F != 0,
            brch::JDPLF => r.dp & 0x0F == 0x0F,
            brch::JDPLNF => r.dp & 0x0F != 0x0F,
            brch::JNSIAK | brch::JNSOAK => true,
            brch::JSIAK | brch::JSOAK => false,
            brch::JNRQM => r.sr & sr::RQM == 0,
            brch::JRQM => r.sr & sr::RQM != 0,
            _ => false,
        }
    }
}

/// The ALU's `function` on accumulator `q` and operand `p`, with `carry` the other
/// accumulator's carry: the result and the accumulator's flags, which were `flags`. Additions
/// and subtractions set S0, Z, the carry and OV0; one that overflows also sets S1 like S0 and
/// flips OV1. The other operations set S0, Z and S1 alike and clear the overflows, and the
/// carry but for the shifts by one (fullsnes, "ALU Opcode"; S1 of the logical operations is
/// not documented by NEC, and games need it so).
fn calculate(function: u32, q: u16, p: u16, carry: bool, flags: Flags) -> (u16, Flags) {
    let c = u16::from(carry);
    let add = |p: u16, c: u16| {
        let sum = u32::from(q) + u32::from(p) + u32::from(c);
        let r = sum as u16;
        (r, sum > 0xFFFF, Some((q ^ r) & (p ^ r) & 0x8000 != 0))
    };
    let sub = |p: u16, c: u16| {
        let r = q.wrapping_sub(p).wrapping_sub(c);
        (r, u32::from(q) < u32::from(p) + u32::from(c), Some((q ^ p) & (q ^ r) & 0x8000 != 0))
    };
    let (r, carry, overflow) = match function {
        alu::OR => (q | p, false, None),
        alu::AND => (q & p, false, None),
        alu::XOR => (q ^ p, false, None),
        alu::SUB => sub(p, 0),
        alu::ADD => add(p, 0),
        alu::SBB => sub(p, c),
        alu::ADC => add(p, c),
        alu::DEC => sub(1, 0),
        alu::INC => add(1, 0),
        alu::CMP => (!q, false, None),
        alu::SHR1 => (q >> 1 | q & 0x8000, q & 1 != 0, None),
        alu::SHL1 => (q << 1 | c, q & 0x8000 != 0, None),
        alu::SHL2 => (q << 2 | 3, false, None),
        alu::SHL4 => (q << 4 | 0xF, false, None),
        _ => (q.rotate_left(8), false, None),
    };
    let sign = r & 0x8000 != 0;
    let mut f = Flags { s0: sign, z: r == 0, c: carry, ..flags };
    match overflow {
        None => (f.s1, f.ov0, f.ov1) = (sign, false, false),
        Some(ov) => {
            f.ov0 = ov;
            if ov {
                f.s1 = sign;
                f.ov1 = !f.ov1;
            }
        }
    }
    (r, f)
}

#[cfg(test)]
mod tests {
    use super::asm::*;
    use super::*;

    /// A chip that runs `program`, with data ROM `data`.
    fn chip(program: &[u32], data: &[u16]) -> Upd77c25 {
        Upd77c25::new(Firmware::new(program, data))
    }

    /// Run `program` for as many cycles as it has instructions.
    fn run(program: &[u32]) -> Upd77c25 {
        let mut c = chip(program, &[]);
        c.run_until(program.len() as u64);
        c
    }

    #[test]
    fn additions_overflow_into_s1_and_ov1_and_sgn_saturates() {
        let c = run(&[
            ld(0x7000, dst::A),
            ld(0x2000, dst::TR),
            op(alu::ADD, p::IDB, false, src::TR, dst::NON),
            mov(src::SGN, dst::B),
        ]);
        assert_eq!(c.r.a, 0x9000);
        let f = c.r.flags[0];
        assert!(f.ov0 && f.ov1 && f.s0 && f.s1 && !f.c && !f.z, "{f:?}");
        assert_eq!(c.r.b, 0x7FFF, "saturated to the largest positive value");
        // An overflow back into range flips OV1 back; S1 takes the sign again.
        let c = run(&[
            ld(0x7000, dst::A),
            ld(0x2000, dst::TR),
            op(alu::ADD, p::IDB, false, src::TR, dst::NON),
            ld(0x8000, dst::TR),
            op(alu::ADD, p::IDB, false, src::TR, dst::NON),
            mov(src::SGN, dst::B),
        ]);
        assert_eq!(c.r.a, 0x1000);
        let f = c.r.flags[0];
        assert!(f.ov0 && !f.ov1 && !f.s0 && !f.s1 && f.c, "{f:?}");
        assert_eq!(c.r.b, 0x8000);
        // Without an overflow, S1 and OV1 stay.
        let c = run(&[
            ld(0x7000, dst::A),
            ld(0x2000, dst::TR),
            op(alu::ADD, p::IDB, false, src::TR, dst::NON),
            ld(0x7000, dst::TR),
            op(alu::ADD, p::IDB, false, src::TR, dst::NON),
        ]);
        assert_eq!(c.r.a, 0x0000);
        let f = c.r.flags[0];
        assert!(!f.ov0 && f.ov1 && !f.s0 && f.s1 && f.c && f.z, "{f:?}");
        // INC and DEC overflow too.
        let c = run(&[ld(0x8000, dst::B), op(alu::DEC, p::RAM, true, src::TRB, dst::NON)]);
        let f = c.r.flags[1];
        assert_eq!(c.r.b, 0x7FFF);
        assert!(f.ov0 && f.ov1 && !f.s1 && !f.c, "{f:?}");
    }

    #[test]
    fn carries_come_from_the_other_accumulator() {
        let c = run(&[
            ld(0xFFFF, dst::A),
            ld(0x0001, dst::TR),
            op(alu::ADD, p::IDB, false, src::TR, dst::NON),
            ld(0x1000, dst::B),
            op(alu::ADC, p::IDB, true, src::TR, dst::NON),
            op(alu::SHL1, p::RAM, true, src::TRB, dst::NON),
        ]);
        assert_eq!(c.r.a, 0);
        assert!(c.r.flags[0].c && c.r.flags[0].z);
        assert_eq!(c.r.b, (0x1002 << 1) | 1, "ADC and SHL1 took A's carry");
        // A borrow, and SBB's.
        let c = run(&[
            ld(0x0001, dst::B),
            ld(0x0002, dst::TR),
            op(alu::SUB, p::IDB, true, src::TR, dst::NON),
            ld(0x0010, dst::A),
            op(alu::SBB, p::IDB, false, src::TR, dst::NON),
        ]);
        assert_eq!(c.r.b, 0xFFFF);
        assert!(c.r.flags[1].c && c.r.flags[1].s0 && !c.r.flags[1].ov0);
        assert_eq!(c.r.a, 0x000D);
        assert!(!c.r.flags[0].c);
    }

    #[test]
    fn logical_operations_and_shifts_set_s1_and_clear_the_overflows() {
        let c = run(&[
            ld(0x7FFF, dst::A),
            op(alu::INC, p::RAM, false, src::TRB, dst::NON),
            ld(0x8001, dst::TR),
            op(alu::SHR1, p::RAM, false, src::TRB, dst::NON),
        ]);
        assert_eq!(c.r.a, 0xC000);
        let f = c.r.flags[0];
        assert!(f.s1 && f.s0 && !f.ov0 && !f.ov1 && !f.c, "{f:?}");
        for (function, a, result, carry) in [
            (alu::OR, 0x1200, 0x9201, false),
            (alu::AND, 0x8F00, 0x8000, false),
            (alu::XOR, 0x8001, 0x0000, false),
            (alu::CMP, 0x00FF, 0xFF00, false),
            (alu::SHR1, 0x8003, 0xC001, true),
            (alu::SHL1, 0x8001, 0x0002, true),
            (alu::SHL2, 0x4001, 0x0007, false),
            (alu::SHL4, 0x1234, 0x234F, false),
            (alu::XCHG, 0x1234, 0x3412, false),
        ] {
            let c = run(&[ld(a, dst::A), ld(0x8001, dst::TR), op(function, p::IDB, false, src::TR, dst::NON)]);
            assert_eq!(c.r.a, result, "{function:X}");
            let f = c.r.flags[0];
            assert_eq!(
                (f.c, f.z, f.s0, f.s1),
                (carry, result == 0, result >= 0x8000, result >= 0x8000),
                "{function:X}"
            );
        }
    }

    #[test]
    fn the_product_of_k_and_l_is_there_after_the_instruction_that_sets_them() {
        let c = run(&[
            ld(0x4000, dst::K),
            ld(0xC000, dst::L),
            // M: (0x4000 × -0x4000 × 2) >> 16; N, its low word, is 0.
            op(alu::OR, p::M, false, src::TRB, dst::NON),
            op(alu::OR, p::N, true, src::TRB, dst::NON),
        ]);
        assert_eq!((c.r.a, c.r.b), (0xE000, 0x0000));
        let c = run(&[
            ld(0x1234, dst::K),
            ld(0x5678, dst::L),
            ld(0x0003, dst::TR),
            // The product of the K and L before the move to L.
            op(alu::OR, p::N, false, src::TR, dst::L),
            op(alu::OR, p::N, true, src::TRB, dst::NON),
        ]);
        let n = |k: i32, l: i32| ((k * l) as u32) << 1;
        assert_eq!(c.r.a, n(0x1234, 0x5678) as u16);
        assert_eq!(c.r.b, n(0x1234, 3) as u16);
        let c = run(&[ld(0x8000, dst::K), ld(0x8000, dst::L), op(alu::OR, p::M, false, src::TRB, dst::NON)]);
        assert_eq!(c.r.a, 0x8000, "-1 × -1 does not fit");
    }

    #[test]
    fn klr_and_klm_load_both_operands() {
        let mut c = chip(
            &[
                ld(0x0002, dst::RP),
                ld(0x1111, dst::KLR),
                ld(0x0045, dst::DP),
                ld(0x2222, dst::MEM),
                ld(0x0005, dst::DP),
                ld(0x3333, dst::KLM),
                mov(src::RO, dst::TR),
            ],
            &[0, 1, 0xABCD],
        );
        c.run_until(4);
        assert_eq!((c.r.k, c.r.l), (0x1111, 0xABCD));
        c.run_until(7);
        assert_eq!((c.r.k, c.r.l), (0x2222, 0x3333), "K from RAM at DP | $40");
        assert_eq!(c.r.tr, 0xABCD);
    }

    #[test]
    fn dp_and_rp_change_after_the_move() {
        let c = run(&[
            ld(0x003F, dst::DP),
            ld(0x0010, dst::RP),
            // DP's low 4 bits wrap; DPH flips the high ones.
            modify(mov(src::DP, dst::TR), 1, 0x5, true),
            modify(mov(src::DP, dst::TRB), 2, 0, false),
            modify(mov(src::TRB, dst::DP), 3, 0xF, true),
        ]);
        assert_eq!(c.r.tr, 0x003F, "the move read DP before it changed");
        assert_eq!(c.r.trb, 0x0060);
        assert_eq!(c.r.dp, 0x60, "the move to DP wins");
        assert_eq!(c.r.rp, 0x000E);
        let c = run(&[ld(0x0000, dst::RP), modify(mov(src::TRB, dst::NON), 3, 0, true)]);
        assert_eq!((c.r.dp, c.r.rp), (0x00, 0x3FF));
    }

    #[test]
    fn jumps_test_flags_and_calls_return() {
        let c = run(&[
            ld(0x0001, dst::A),
            op(alu::DEC, p::RAM, false, src::TRB, dst::NON),
            jp(brch::JNZA + 2, 5),
            ld(0xDEAD, dst::B),
            ld(0xDEAD, dst::B),
            jp(brch::CALL, 8),
            ld(0x0042, dst::TR),
            jp(brch::JMP, 7),
            return_after(op(alu::INC, p::RAM, false, src::TRB, dst::NON)),
        ]);
        assert_eq!(c.r.b, 0, "JZA skipped the loads");
        assert_eq!((c.r.a, c.r.tr), (1, 0x42), "the call returned after it");
        assert_eq!((c.r.pc, c.r.sp), (7, 0));
        // Every condition on a flag, both ways, of either accumulator.
        for flag in 0..6 {
            for acc in 0..2 {
                for (set, want) in [(false, false), (false, true), (true, false), (true, true)] {
                    let branch = brch::JNCA + flag * 8 + acc * 4 + u32::from(want) * 2;
                    let mut c = chip(&[jp(branch, 0x400)], &[]);
                    let f = &mut c.r.flags[acc as usize];
                    *[&mut f.c, &mut f.z, &mut f.ov0, &mut f.ov1, &mut f.s0, &mut f.s1][flag as usize] = set;
                    c.step();
                    assert_eq!(c.r.pc == 0x400, set == want, "branch {branch:03X}");
                }
            }
        }
        for (branch, dp, taken) in [
            (brch::JDPL0, 0x30, true),
            (brch::JDPL0, 0x31, false),
            (brch::JDPLN0, 0x31, true),
            (brch::JDPLF, 0x0F, true),
            (brch::JDPLNF, 0x0F, false),
            (brch::JNSIAK, 0, true),
            (brch::JSOAK, 0, false),
            (brch::JRQM, 0, false),
            (brch::JNRQM, 0, true),
            (0x101, 0, false),
        ] {
            let mut c = chip(&[jp(branch, 0x400)], &[]);
            c.r.dp = dp;
            c.step();
            assert_eq!(c.r.pc == 0x400, taken, "branch {branch:03X}");
        }
    }

    #[test]
    fn dr_transfers_16_bits_low_byte_first_and_rqm_hands_over() {
        // Ask for a word and wait for it, add 1, hand it back. The read of the word leaves
        // RQM clear until the result is there.
        let mut c = chip(
            &[
                mov(src::DR, dst::NON),
                jp(brch::JRQM, 1),
                mov(src::DRNF, dst::A),
                op(alu::INC, p::RAM, false, src::TRB, dst::NON),
                mov(src::A, dst::DR),
                jp(brch::JRQM, 5),
                jp(brch::JMP, 0),
            ],
            &[],
        );
        c.run_until(10);
        assert_eq!(c.read(Port::Status), 0x80, "RQM: the chip waits for a word");
        assert_eq!(c.r.cycles, 10, "it waited without running");
        c.write(Port::Data, 0x34);
        assert_eq!(c.read(Port::Status), 0x90, "DRS: the high byte is to come");
        c.write(Port::Data, 0x12);
        assert_eq!(c.read(Port::Status), 0x00);
        c.run_until(20);
        assert_eq!(c.read(Port::Status), 0x80, "the result is there");
        assert_eq!(c.read(Port::Data), 0x35);
        assert_eq!(c.read(Port::Data), 0x12);
        assert_eq!(c.read(Port::Status), 0x00);
        c.run_until(30);
        assert_eq!(c.r.pc, 1);
        assert_eq!(c.read(Port::Status), 0x80, "the chip asks for the next word");
    }

    #[test]
    fn dr_in_8_bit_mode_hands_over_a_byte_at_a_time() {
        let mut c = chip(
            &[
                ld(sr::DRC | sr::USF0 | sr::RQM | sr::DRS, dst::SR),
                ld(0xABCD, dst::DR),
                jp(brch::JRQM, 2),
                jp(brch::JMP, 3),
            ],
            &[],
        );
        c.run_until(3);
        assert_eq!(c.r.sr, sr::RQM | sr::DRC | sr::USF0, "RQM and DRS are not the chip's to write");
        assert_eq!(c.read(Port::Status), 0xA4);
        assert_eq!(c.read(Port::Data), 0xCD);
        assert_eq!(c.read(Port::Status), 0x24);
        c.write(Port::Status, 0xFF);
        assert_eq!(c.r.sr, sr::DRC | sr::USF0, "SR is read-only to the S-CPU");
        c.write(Port::Data, 0x99);
        assert_eq!(c.r.dr, 0xAB99);
    }

    #[test]
    fn a_jump_to_itself_waits_as_it_would_running() {
        let program = [
            ld(0x0005, dst::TR),
            mov(src::TR, dst::A),
            op(alu::DEC, p::RAM, false, src::TRB, dst::NON),
            jp(brch::JNZA, 2),
            mov(src::A, dst::DR),
            jp(brch::JRQM, 5),
            jp(brch::JMP, 0),
        ];
        let (mut skipping, mut stepping) = (chip(&program, &[]), chip(&program, &[]));
        for until in [7, 100, 101, 1000] {
            skipping.run_until(until);
            while stepping.r.cycles < until {
                stepping.step();
            }
            assert_eq!(skipping, stepping, "at {until}");
            skipping.read(Port::Data);
            skipping.read(Port::Data);
            stepping.read(Port::Data);
            stepping.read(Port::Data);
        }
    }

    #[test]
    fn reset_starts_the_program_again_and_keeps_ram() {
        let mut c = chip(
            &[
                ld(0x1234, dst::MEM),
                ld(0x8000, dst::A),
                op(alu::INC, p::RAM, false, src::TRB, dst::B),
                ld(sr::USF1, dst::SR),
            ],
            &[],
        );
        c.run_until(4);
        c.reset();
        assert_eq!((c.r.pc, c.r.sr, c.r.rp), (0, 0, 0x3FF));
        assert_eq!(c.r.flags, [Flags::default(); 2]);
        assert_eq!((c.r.ram[0], c.r.a), (0x1234, 0x8001));
    }

    #[test]
    fn dumps_of_either_byte_order_and_the_padded_ones_load_alike() {
        let program: Vec<u32> = (0..PROGRAM_WORDS as u32)
            .map(|i| if i == 0 { jp(brch::JRQM, 0) } else { (i * 0x1357) & 0xFF_FFFF })
            .collect();
        let data: Vec<u16> = (0..DATA_WORDS as u16).map(|i| i.wrapping_mul(0x2468)).collect();
        let want = Firmware::new(&program, &data);
        let little: Vec<u8> = program
            .iter()
            .flat_map(|w| w.to_le_bytes()[..3].to_vec())
            .chain(data.iter().flat_map(|w| w.to_le_bytes()))
            .collect();
        let big: Vec<u8> = program
            .iter()
            .flat_map(|w| w.to_be_bytes()[1..].to_vec())
            .chain(data.iter().flat_map(|w| w.to_be_bytes()))
            .collect();
        let padded: Vec<u8> = program
            .iter()
            .flat_map(|w| [w.to_be_bytes()[1], w.to_be_bytes()[2], w.to_be_bytes()[3], 0xFF])
            .chain(data.iter().flat_map(|w| w.to_be_bytes()))
            .collect();
        assert_eq!(Firmware::from_image(&little).unwrap(), want);
        assert_eq!(Firmware::from_image(&big).unwrap(), want);
        assert_eq!(Firmware::from_image(&padded).unwrap(), want);
        let (p, d) = little.split_at(Firmware::PROGRAM_BYTES);
        assert_eq!(Firmware::from_parts(p, d).unwrap(), want);
        assert_eq!(Firmware::from_image(&little[1..]), Err(FirmwareError::Size(8191)));
        assert_eq!(Firmware::from_parts(d, p), Err(FirmwareError::PartSizes(2048, 6144)));
    }
}
