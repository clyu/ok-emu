//! A small assembler, for the code of the replacement BIOS and the programs of tests.
//!
//! Each method adds the instruction of its name; branches and jumps go to labels, which may come
//! later. Nothing fills delay slots.

use std::collections::HashMap;

/// Registers.
pub mod reg {
    pub const ZERO: u32 = 0;
    pub const AT: u32 = 1;
    pub const V0: u32 = 2;
    pub const V1: u32 = 3;
    pub const A0: u32 = 4;
    pub const A1: u32 = 5;
    pub const A2: u32 = 6;
    pub const A3: u32 = 7;
    pub const T0: u32 = 8;
    pub const T1: u32 = 9;
    pub const T2: u32 = 10;
    pub const T3: u32 = 11;
    pub const T4: u32 = 12;
    pub const T5: u32 = 13;
    pub const T6: u32 = 14;
    pub const T7: u32 = 15;
    pub const S0: u32 = 16;
    pub const S1: u32 = 17;
    pub const S2: u32 = 18;
    pub const S3: u32 = 19;
    pub const S4: u32 = 20;
    pub const S5: u32 = 21;
    pub const S6: u32 = 22;
    pub const S7: u32 = 23;
    pub const T8: u32 = 24;
    pub const T9: u32 = 25;
    pub const K0: u32 = 26;
    pub const K1: u32 = 27;
    pub const GP: u32 = 28;
    pub const SP: u32 = 29;
    pub const FP: u32 = 30;
    pub const RA: u32 = 31;
}

/// How an instruction names its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fix {
    Branch,
    Jump,
    /// The two instructions that make an address.
    Address,
}

/// Instructions one after the other from an address on.
#[derive(Debug, Default)]
pub struct Asm {
    base: u32,
    words: Vec<u32>,
    labels: HashMap<String, u32>,
    fixes: Vec<(usize, String, Fix)>,
}

/// Methods for instructions of one form each.
macro_rules! forms {
    ($($name:ident = $op:expr => $form:ident;)*) => { $(forms!(@$form $name $op);)* };
    (@three $name:ident $op:expr) => {
        pub fn $name(&mut self, d: u32, s: u32, t: u32) -> &mut Self {
            self.word($op | s << 21 | t << 16 | d << 11)
        }
    };
    (@by_register $name:ident $op:expr) => {
        pub fn $name(&mut self, d: u32, t: u32, s: u32) -> &mut Self {
            self.word($op | s << 21 | t << 16 | d << 11)
        }
    };
    (@shift $name:ident $op:expr) => {
        pub fn $name(&mut self, d: u32, t: u32, by: u32) -> &mut Self {
            self.word($op | t << 16 | d << 11 | by << 6)
        }
    };
    (@immediate $name:ident $op:expr) => {
        pub fn $name(&mut self, t: u32, s: u32, v: i32) -> &mut Self {
            self.word($op << 26 | s << 21 | t << 16 | v as u32 & 0xFFFF)
        }
    };
    (@memory $name:ident $op:expr) => {
        pub fn $name(&mut self, t: u32, offset: i32, s: u32) -> &mut Self {
            self.word($op << 26 | s << 21 | t << 16 | offset as u32 & 0xFFFF)
        }
    };
    (@pair $name:ident $op:expr) => {
        pub fn $name(&mut self, s: u32, t: u32) -> &mut Self {
            self.word($op | s << 21 | t << 16)
        }
    };
    (@to $name:ident $op:expr) => {
        pub fn $name(&mut self, d: u32) -> &mut Self {
            self.word($op | d << 11)
        }
    };
    (@from $name:ident $op:expr) => {
        pub fn $name(&mut self, s: u32) -> &mut Self {
            self.word($op | s << 21)
        }
    };
    (@branch_two $name:ident $op:expr) => {
        pub fn $name(&mut self, s: u32, t: u32, label: &str) -> &mut Self {
            self.fix(label, Fix::Branch);
            self.word($op << 26 | s << 21 | t << 16)
        }
    };
    (@branch_one $name:ident $op:expr) => {
        pub fn $name(&mut self, s: u32, label: &str) -> &mut Self {
            self.fix(label, Fix::Branch);
            self.word($op | s << 21)
        }
    };
    (@coprocessor $name:ident $op:expr) => {
        pub fn $name(&mut self, t: u32, n: u32) -> &mut Self {
            self.word($op | t << 16 | n << 11)
        }
    };
    (@plain $name:ident $op:expr) => {
        pub fn $name(&mut self) -> &mut Self {
            self.word($op)
        }
    };
}

impl Asm {
    pub fn new(base: u32) -> Self {
        Self { base, ..Self::default() }
    }

    /// The address of the next instruction.
    pub fn here(&self) -> u32 {
        self.base + 4 * self.words.len() as u32
    }

    pub fn word(&mut self, w: u32) -> &mut Self {
        self.words.push(w);
        self
    }

    pub fn label(&mut self, name: &str) -> &mut Self {
        let was = self.labels.insert(name.to_owned(), self.here());
        assert!(was.is_none(), "label {name} is there twice");
        self
    }

    /// Fills with instructions that do nothing up to `address`.
    pub fn pad_to(&mut self, address: u32) -> &mut Self {
        assert!(self.here() <= address, "the code before ${address:X} is too long");
        while self.here() < address {
            self.nop();
        }
        self
    }

    fn fix(&mut self, label: &str, how: Fix) {
        self.fixes.push((self.words.len(), label.to_owned(), how));
    }

    pub fn nop(&mut self) -> &mut Self {
        self.word(0)
    }

    pub fn mov(&mut self, d: u32, s: u32) -> &mut Self {
        self.addu(d, s, 0)
    }

    /// Loads any 32-bit value, with one or two instructions.
    pub fn li(&mut self, t: u32, v: u32) -> &mut Self {
        if v as i32 >= -0x8000 && (v as i32) < 0x8000 {
            return self.addiu(t, 0, v as i32);
        }
        self.lui(t, v >> 16);
        if v & 0xFFFF != 0 { self.ori(t, t, v as i32) } else { self }
    }

    /// Loads the address of a label, with two instructions.
    pub fn la(&mut self, t: u32, label: &str) -> &mut Self {
        self.fix(label, Fix::Address);
        self.lui(t, 0).ori(t, t, 0)
    }

    pub fn lui(&mut self, t: u32, v: u32) -> &mut Self {
        self.word(0x0F << 26 | t << 16 | v & 0xFFFF)
    }

    pub fn j(&mut self, label: &str) -> &mut Self {
        self.fix(label, Fix::Jump);
        self.word(2 << 26)
    }

    pub fn jal(&mut self, label: &str) -> &mut Self {
        self.fix(label, Fix::Jump);
        self.word(3 << 26)
    }

    pub fn jalr(&mut self, d: u32, s: u32) -> &mut Self {
        self.word(9 | s << 21 | d << 11)
    }

    pub fn b(&mut self, label: &str) -> &mut Self {
        self.beq(0, 0, label)
    }

    /// An instruction that only the replacement BIOS knows.
    pub fn trap(&mut self, n: u32) -> &mut Self {
        self.word(super::bios::TRAP | n)
    }

    /// A command of the GTE.
    pub fn cop2(&mut self, command: u32) -> &mut Self {
        self.word(0x4A00_0000 | command)
    }

    forms! {
        add = 0x20 => three;
        addu = 0x21 => three;
        sub = 0x22 => three;
        subu = 0x23 => three;
        and = 0x24 => three;
        or = 0x25 => three;
        xor = 0x26 => three;
        nor = 0x27 => three;
        slt = 0x2A => three;
        sltu = 0x2B => three;
        sll = 0 => shift;
        srl = 2 => shift;
        sra = 3 => shift;
        sllv = 4 => by_register;
        srlv = 6 => by_register;
        srav = 7 => by_register;
        jr = 8 => from;
        syscall = 0xC => plain;
        brk = 0xD => plain;
        mfhi = 0x10 => to;
        mthi = 0x11 => from;
        mflo = 0x12 => to;
        mtlo = 0x13 => from;
        mult = 0x18 => pair;
        multu = 0x19 => pair;
        div = 0x1A => pair;
        divu = 0x1B => pair;
        addi = 8 => immediate;
        addiu = 9 => immediate;
        slti = 0xA => immediate;
        sltiu = 0xB => immediate;
        andi = 0xC => immediate;
        ori = 0xD => immediate;
        xori = 0xE => immediate;
        beq = 4 => branch_two;
        bne = 5 => branch_two;
        blez = 6 << 26 => branch_one;
        bgtz = 7 << 26 => branch_one;
        bltz = 1 << 26 => branch_one;
        bgez = 1 << 26 | 1 << 16 => branch_one;
        bltzal = 1 << 26 | 0x10 << 16 => branch_one;
        bgezal = 1 << 26 | 0x11 << 16 => branch_one;
        lb = 0x20 => memory;
        lh = 0x21 => memory;
        lwl = 0x22 => memory;
        lw = 0x23 => memory;
        lbu = 0x24 => memory;
        lhu = 0x25 => memory;
        lwr = 0x26 => memory;
        sb = 0x28 => memory;
        sh = 0x29 => memory;
        swl = 0x2A => memory;
        sw = 0x2B => memory;
        swr = 0x2E => memory;
        lwc2 = 0x32 => memory;
        swc2 = 0x3A => memory;
        mfc0 = 0x4000_0000 => coprocessor;
        mtc0 = 0x4080_0000 => coprocessor;
        rfe = 0x4200_0010 => plain;
        mfc2 = 0x4800_0000 => coprocessor;
        cfc2 = 0x4840_0000 => coprocessor;
        mtc2 = 0x4880_0000 => coprocessor;
        ctc2 = 0x48C0_0000 => coprocessor;
    }

    /// The code, with its labels filled in, and where they are.
    pub fn finish(mut self) -> (Vec<u32>, HashMap<String, u32>) {
        for (at, label, how) in &self.fixes {
            let to = *self.labels.get(label).unwrap_or_else(|| panic!("no label {label}"));
            let after = self.base + 4 * *at as u32 + 4;
            match how {
                Fix::Branch => {
                    let words = (to.wrapping_sub(after) as i32) >> 2;
                    assert!(i16::try_from(words).is_ok(), "{label} is too far away");
                    self.words[*at] |= words as u32 & 0xFFFF;
                }
                Fix::Jump => self.words[*at] |= to >> 2 & 0x3FF_FFFF,
                Fix::Address => {
                    self.words[*at] |= to >> 16;
                    self.words[*at + 1] |= to & 0xFFFF;
                }
            }
        }
        (self.words, self.labels)
    }
}
