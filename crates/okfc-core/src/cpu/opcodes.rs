//! 6502 (2A03) opcode metadata shared by the interpreter, the disassembler and the JIT frontend.
//!
//! Reference: <https://www.nesdev.org/wiki/CPU_unofficial_opcodes>

/// Addressing modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AddrMode {
    /// Implied (no operand).
    Imp,
    /// Accumulator (`ASL A`).
    Acc,
    /// Immediate (`#$nn`).
    Imm,
    /// Zero page (`$nn`).
    Zp,
    /// Zero page indexed by X (`$nn,X`).
    Zpx,
    /// Zero page indexed by Y (`$nn,Y`).
    Zpy,
    /// Absolute (`$nnnn`).
    Abs,
    /// Absolute indexed by X (`$nnnn,X`).
    Abx,
    /// Absolute indexed by Y (`$nnnn,Y`).
    Aby,
    /// Indexed indirect (`($nn,X)`).
    Izx,
    /// Indirect indexed (`($nn),Y`).
    Izy,
    /// Absolute indirect, only used by `JMP ($nnnn)`.
    Ind,
    /// PC-relative, only used by branches.
    Rel,
}

impl AddrMode {
    /// Total instruction length in bytes (opcode included).
    pub const fn size(self) -> u8 {
        match self {
            AddrMode::Imp | AddrMode::Acc => 1,
            AddrMode::Imm
            | AddrMode::Zp
            | AddrMode::Zpx
            | AddrMode::Zpy
            | AddrMode::Izx
            | AddrMode::Izy
            | AddrMode::Rel => 2,
            AddrMode::Abs | AddrMode::Abx | AddrMode::Aby | AddrMode::Ind => 3,
        }
    }
}

/// Instruction mnemonics, including the unofficial ones.
#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mnemonic {
    ADC,
    AND,
    ASL,
    BCC,
    BCS,
    BEQ,
    BIT,
    BMI,
    BNE,
    BPL,
    BRK,
    BVC,
    BVS,
    CLC,
    CLD,
    CLI,
    CLV,
    CMP,
    CPX,
    CPY,
    DEC,
    DEX,
    DEY,
    EOR,
    INC,
    INX,
    INY,
    JMP,
    JSR,
    LDA,
    LDX,
    LDY,
    LSR,
    NOP,
    ORA,
    PHA,
    PHP,
    PLA,
    PLP,
    ROL,
    ROR,
    RTI,
    RTS,
    SBC,
    SEC,
    SED,
    SEI,
    STA,
    STX,
    STY,
    TAX,
    TAY,
    TSX,
    TXA,
    TXS,
    TYA,
    // Unofficial.
    /// `AND #imm` then `LSR A` (a.k.a. ASR).
    ALR,
    /// `AND #imm`, C = N.
    ANC,
    /// `AND #imm` then `ROR A` with odd flag behaviour.
    ARR,
    /// X = (A & X) - imm (a.k.a. SBX).
    AXS,
    /// DEC then CMP.
    DCP,
    /// INC then SBC (a.k.a. ISC).
    ISB,
    /// Halts the CPU (a.k.a. KIL/STP).
    JAM,
    /// A = X = S = M & S.
    LAS,
    /// LDA + LDX.
    LAX,
    /// Unstable `LAX #imm` (a.k.a. ATX/OAL).
    LXA,
    /// ROL then AND.
    RLA,
    /// ROR then ADC.
    RRA,
    /// M = A & X.
    SAX,
    /// M = A & X & (H+1) (a.k.a. AHX/AXA).
    SHA,
    /// M = X & (H+1) (a.k.a. SXA/XAS).
    SHX,
    /// M = Y & (H+1) (a.k.a. SYA/SAY).
    SHY,
    /// ASL then ORA.
    SLO,
    /// LSR then EOR.
    SRE,
    /// S = A & X, M = S & (H+1) (a.k.a. SHS/XAS).
    TAS,
    /// Unstable A = (A | magic) & X & imm (a.k.a. ANE).
    XAA,
}

impl Mnemonic {
    /// Mnemonic text as printed by Nintendulator / nestest.log.
    pub const fn as_str(self) -> &'static str {
        use Mnemonic::*;
        match self {
            ADC => "ADC",
            AND => "AND",
            ASL => "ASL",
            BCC => "BCC",
            BCS => "BCS",
            BEQ => "BEQ",
            BIT => "BIT",
            BMI => "BMI",
            BNE => "BNE",
            BPL => "BPL",
            BRK => "BRK",
            BVC => "BVC",
            BVS => "BVS",
            CLC => "CLC",
            CLD => "CLD",
            CLI => "CLI",
            CLV => "CLV",
            CMP => "CMP",
            CPX => "CPX",
            CPY => "CPY",
            DEC => "DEC",
            DEX => "DEX",
            DEY => "DEY",
            EOR => "EOR",
            INC => "INC",
            INX => "INX",
            INY => "INY",
            JMP => "JMP",
            JSR => "JSR",
            LDA => "LDA",
            LDX => "LDX",
            LDY => "LDY",
            LSR => "LSR",
            NOP => "NOP",
            ORA => "ORA",
            PHA => "PHA",
            PHP => "PHP",
            PLA => "PLA",
            PLP => "PLP",
            ROL => "ROL",
            ROR => "ROR",
            RTI => "RTI",
            RTS => "RTS",
            SBC => "SBC",
            SEC => "SEC",
            SED => "SED",
            SEI => "SEI",
            STA => "STA",
            STX => "STX",
            STY => "STY",
            TAX => "TAX",
            TAY => "TAY",
            TSX => "TSX",
            TXA => "TXA",
            TXS => "TXS",
            TYA => "TYA",
            ALR => "ALR",
            ANC => "ANC",
            ARR => "ARR",
            AXS => "AXS",
            DCP => "DCP",
            ISB => "ISB",
            JAM => "JAM",
            LAS => "LAS",
            LAX => "LAX",
            LXA => "LXA",
            RLA => "RLA",
            RRA => "RRA",
            SAX => "SAX",
            SHA => "SHA",
            SHX => "SHX",
            SHY => "SHY",
            SLO => "SLO",
            SRE => "SRE",
            TAS => "TAS",
            XAA => "XAA",
        }
    }

    /// How the instruction touches its memory operand.
    pub const fn access(self) -> Access {
        use Mnemonic::*;
        match self {
            LDA | LDX | LDY | EOR | AND | ORA | ADC | SBC | CMP | CPX | CPY | BIT | NOP | LAX | LAS | ANC | ALR
            | ARR | XAA | LXA | AXS => Access::Read,
            STA | STX | STY | SAX | SHA | SHX | SHY | TAS => Access::Write,
            ASL | LSR | ROL | ROR | INC | DEC | SLO | RLA | SRE | RRA | DCP | ISB => Access::Rmw,
            _ => Access::None,
        }
    }

    /// True for the conditional branches.
    pub const fn is_branch(self) -> bool {
        use Mnemonic::*;
        matches!(self, BPL | BMI | BVC | BVS | BCC | BCS | BNE | BEQ)
    }
}

/// Memory access class of an instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    /// Control flow, stack, implied register ops.
    None,
    /// Reads its operand (immediate operands come from the instruction stream).
    Read,
    /// Writes its operand.
    Write,
    /// Read-modify-write (with `Acc` mode it operates on A and touches no memory).
    Rmw,
}

/// Static description of one opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpInfo {
    pub opcode: u8,
    pub mnemonic: Mnemonic,
    pub mode: AddrMode,
    pub access: Access,
    /// Base cycle count (no page-cross or taken-branch penalties).
    pub cycles: u8,
    /// +1 cycle when the indexed address crosses a page (indexed reads only).
    pub page_penalty: bool,
    /// Documented by the MOS datasheet.
    pub official: bool,
}

impl OpInfo {
    /// Instruction length in bytes.
    pub const fn size(&self) -> u8 {
        self.mode.size()
    }
}

use AddrMode::*;
use Mnemonic::*;

#[rustfmt::skip]
const RAW: [(Mnemonic, AddrMode); 256] = [
    // 0x00
    (BRK, Imp), (ORA, Izx), (JAM, Imp), (SLO, Izx), (NOP, Zp ), (ORA, Zp ), (ASL, Zp ), (SLO, Zp ),
    (PHP, Imp), (ORA, Imm), (ASL, Acc), (ANC, Imm), (NOP, Abs), (ORA, Abs), (ASL, Abs), (SLO, Abs),
    // 0x10
    (BPL, Rel), (ORA, Izy), (JAM, Imp), (SLO, Izy), (NOP, Zpx), (ORA, Zpx), (ASL, Zpx), (SLO, Zpx),
    (CLC, Imp), (ORA, Aby), (NOP, Imp), (SLO, Aby), (NOP, Abx), (ORA, Abx), (ASL, Abx), (SLO, Abx),
    // 0x20
    (JSR, Abs), (AND, Izx), (JAM, Imp), (RLA, Izx), (BIT, Zp ), (AND, Zp ), (ROL, Zp ), (RLA, Zp ),
    (PLP, Imp), (AND, Imm), (ROL, Acc), (ANC, Imm), (BIT, Abs), (AND, Abs), (ROL, Abs), (RLA, Abs),
    // 0x30
    (BMI, Rel), (AND, Izy), (JAM, Imp), (RLA, Izy), (NOP, Zpx), (AND, Zpx), (ROL, Zpx), (RLA, Zpx),
    (SEC, Imp), (AND, Aby), (NOP, Imp), (RLA, Aby), (NOP, Abx), (AND, Abx), (ROL, Abx), (RLA, Abx),
    // 0x40
    (RTI, Imp), (EOR, Izx), (JAM, Imp), (SRE, Izx), (NOP, Zp ), (EOR, Zp ), (LSR, Zp ), (SRE, Zp ),
    (PHA, Imp), (EOR, Imm), (LSR, Acc), (ALR, Imm), (JMP, Abs), (EOR, Abs), (LSR, Abs), (SRE, Abs),
    // 0x50
    (BVC, Rel), (EOR, Izy), (JAM, Imp), (SRE, Izy), (NOP, Zpx), (EOR, Zpx), (LSR, Zpx), (SRE, Zpx),
    (CLI, Imp), (EOR, Aby), (NOP, Imp), (SRE, Aby), (NOP, Abx), (EOR, Abx), (LSR, Abx), (SRE, Abx),
    // 0x60
    (RTS, Imp), (ADC, Izx), (JAM, Imp), (RRA, Izx), (NOP, Zp ), (ADC, Zp ), (ROR, Zp ), (RRA, Zp ),
    (PLA, Imp), (ADC, Imm), (ROR, Acc), (ARR, Imm), (JMP, Ind), (ADC, Abs), (ROR, Abs), (RRA, Abs),
    // 0x70
    (BVS, Rel), (ADC, Izy), (JAM, Imp), (RRA, Izy), (NOP, Zpx), (ADC, Zpx), (ROR, Zpx), (RRA, Zpx),
    (SEI, Imp), (ADC, Aby), (NOP, Imp), (RRA, Aby), (NOP, Abx), (ADC, Abx), (ROR, Abx), (RRA, Abx),
    // 0x80
    (NOP, Imm), (STA, Izx), (NOP, Imm), (SAX, Izx), (STY, Zp ), (STA, Zp ), (STX, Zp ), (SAX, Zp ),
    (DEY, Imp), (NOP, Imm), (TXA, Imp), (XAA, Imm), (STY, Abs), (STA, Abs), (STX, Abs), (SAX, Abs),
    // 0x90
    (BCC, Rel), (STA, Izy), (JAM, Imp), (SHA, Izy), (STY, Zpx), (STA, Zpx), (STX, Zpy), (SAX, Zpy),
    (TYA, Imp), (STA, Aby), (TXS, Imp), (TAS, Aby), (SHY, Abx), (STA, Abx), (SHX, Aby), (SHA, Aby),
    // 0xA0
    (LDY, Imm), (LDA, Izx), (LDX, Imm), (LAX, Izx), (LDY, Zp ), (LDA, Zp ), (LDX, Zp ), (LAX, Zp ),
    (TAY, Imp), (LDA, Imm), (TAX, Imp), (LXA, Imm), (LDY, Abs), (LDA, Abs), (LDX, Abs), (LAX, Abs),
    // 0xB0
    (BCS, Rel), (LDA, Izy), (JAM, Imp), (LAX, Izy), (LDY, Zpx), (LDA, Zpx), (LDX, Zpy), (LAX, Zpy),
    (CLV, Imp), (LDA, Aby), (TSX, Imp), (LAS, Aby), (LDY, Abx), (LDA, Abx), (LDX, Aby), (LAX, Aby),
    // 0xC0
    (CPY, Imm), (CMP, Izx), (NOP, Imm), (DCP, Izx), (CPY, Zp ), (CMP, Zp ), (DEC, Zp ), (DCP, Zp ),
    (INY, Imp), (CMP, Imm), (DEX, Imp), (AXS, Imm), (CPY, Abs), (CMP, Abs), (DEC, Abs), (DCP, Abs),
    // 0xD0
    (BNE, Rel), (CMP, Izy), (JAM, Imp), (DCP, Izy), (NOP, Zpx), (CMP, Zpx), (DEC, Zpx), (DCP, Zpx),
    (CLD, Imp), (CMP, Aby), (NOP, Imp), (DCP, Aby), (NOP, Abx), (CMP, Abx), (DEC, Abx), (DCP, Abx),
    // 0xE0
    (CPX, Imm), (SBC, Izx), (NOP, Imm), (ISB, Izx), (CPX, Zp ), (SBC, Zp ), (INC, Zp ), (ISB, Zp ),
    (INX, Imp), (SBC, Imm), (NOP, Imp), (SBC, Imm), (CPX, Abs), (SBC, Abs), (INC, Abs), (ISB, Abs),
    // 0xF0
    (BEQ, Rel), (SBC, Izy), (JAM, Imp), (ISB, Izy), (NOP, Zpx), (SBC, Zpx), (INC, Zpx), (ISB, Zpx),
    (SED, Imp), (SBC, Aby), (NOP, Imp), (ISB, Aby), (NOP, Abx), (SBC, Abx), (INC, Abx), (ISB, Abx),
];

const fn is_unofficial_mnemonic(m: Mnemonic) -> bool {
    matches!(
        m,
        ALR | ANC
            | ARR
            | AXS
            | DCP
            | ISB
            | JAM
            | LAS
            | LAX
            | LXA
            | RLA
            | RRA
            | SAX
            | SHA
            | SHX
            | SHY
            | SLO
            | SRE
            | TAS
            | XAA
    )
}

const fn base_cycles(m: Mnemonic, mode: AddrMode) -> u8 {
    match m {
        BRK => 7,
        RTI | RTS | JSR => 6,
        PHA | PHP => 3,
        PLA | PLP => 4,
        JMP => {
            if matches!(mode, Abs) {
                3
            } else {
                5
            }
        }
        _ => {
            let rmw = matches!(m.access(), Access::Rmw);
            let write = matches!(m.access(), Access::Write);
            match mode {
                Imp | Acc | Imm | Rel => 2,
                Zp => {
                    if rmw {
                        5
                    } else {
                        3
                    }
                }
                Zpx | Zpy => {
                    if rmw {
                        6
                    } else {
                        4
                    }
                }
                Abs => {
                    if rmw {
                        6
                    } else {
                        4
                    }
                }
                Abx | Aby => {
                    if rmw {
                        7
                    } else if write {
                        5
                    } else {
                        4
                    }
                }
                Izx => {
                    if rmw {
                        8
                    } else {
                        6
                    }
                }
                Izy => {
                    if rmw {
                        8
                    } else if write {
                        6
                    } else {
                        5
                    }
                }
                Ind => 5,
            }
        }
    }
}

const fn build() -> [OpInfo; 256] {
    let mut out = [OpInfo {
        opcode: 0,
        mnemonic: BRK,
        mode: Imp,
        access: Access::None,
        cycles: 0,
        page_penalty: false,
        official: false,
    }; 256];
    let mut i = 0;
    while i < 256 {
        let (m, mode) = RAW[i];
        // Implied NOPs touch no operand even though NOP is a read-class mnemonic.
        let access = if matches!(mode, Imp) { Access::None } else { m.access() };
        let official = !(is_unofficial_mnemonic(m) || (matches!(m, NOP) && i != 0xEA) || i == 0xEB);
        out[i] = OpInfo {
            opcode: i as u8,
            mnemonic: m,
            mode,
            access,
            cycles: base_cycles(m, mode),
            page_penalty: matches!(access, Access::Read) && matches!(mode, Abx | Aby | Izy),
            official,
        };
        i += 1;
    }
    out
}

/// The full opcode table, indexed by opcode byte.
pub static OPCODES: [OpInfo; 256] = build();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_count() {
        assert_eq!(OPCODES.iter().filter(|o| o.official).count(), 151);
    }

    #[test]
    fn spot_check_cycles() {
        let c = |op: usize| OPCODES[op].cycles;
        assert_eq!(c(0xA9), 2); // LDA #
        assert_eq!(c(0xAD), 4); // LDA abs
        assert_eq!(c(0xBD), 4); // LDA abs,X (+1)
        assert_eq!(c(0x9D), 5); // STA abs,X
        assert_eq!(c(0xFE), 7); // INC abs,X
        assert_eq!(c(0x91), 6); // STA (zp),Y
        assert_eq!(c(0xB1), 5); // LDA (zp),Y (+1)
        assert_eq!(c(0x03), 8); // SLO (zp,X)
        assert_eq!(c(0x6C), 5); // JMP (ind)
        assert_eq!(c(0x4C), 3); // JMP abs
        assert_eq!(c(0x20), 6); // JSR
        assert_eq!(c(0x1C), 4); // NOP abs,X (+1)
        assert!(OPCODES[0x1C].page_penalty);
        assert!(!OPCODES[0x9D].page_penalty);
    }
}
