//! The disassembler.

use super::REGISTER_NAMES as R;

/// Where an instruction leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Next,
    /// A branch to the address, taken or not.
    Branch(u32),
    /// A jump to the address; `true` if it is a call.
    Jump(u32, bool),
    /// A jump to a register's address; `true` if it is a call.
    Register(u32, bool),
    /// An exception: SYSCALL or BREAK.
    Exception,
}

/// Where the instruction `op` at `pc` leads, after the one in its delay slot.
pub fn flow(pc: u32, op: u32) -> Flow {
    let next = pc.wrapping_add(4);
    let branch = Flow::Branch(next.wrapping_add((op as i16 as u32) << 2));
    let jump = next & 0xF000_0000 | (op & 0x3FF_FFFF) << 2;
    match (op >> 26, op & 0x3F) {
        (0, 8) => Flow::Register(op >> 21 & 31, false),
        (0, 9) => Flow::Register(op >> 21 & 31, true),
        (0, 0xC | 0xD) => Flow::Exception,
        (1, _) | (4..=7, _) => branch,
        (0x12, _) if op >> 21 & 31 == 8 => branch,
        (2, _) => Flow::Jump(jump, false),
        (3, _) => Flow::Jump(jump, true),
        _ => Flow::Next,
    }
}

const COP0: [&str; 16] = [
    "r0", "r1", "r2", "bpc", "r4", "bda", "tar", "dcic", "badvaddr", "bdam", "r10", "bpcm", "sr", "cause", "epc",
    "prid",
];

/// The instruction `op` at `pc` as text.
pub fn disassemble(pc: u32, op: u32) -> String {
    let r = |shift: u32| R[(op >> shift & 31) as usize];
    let (rs, rt, rd) = (r(21), r(16), r(11));
    let (rd_n, shift) = (op >> 11 & 31, op >> 6 & 31);
    let imm = i32::from(op as i16);
    let signed = if imm < 0 { format!("-0x{:X}", -imm) } else { format!("0x{imm:X}") };
    let target = match flow(pc, op) {
        Flow::Branch(to) | Flow::Jump(to, _) => to,
        _ => 0,
    };
    let unknown = || format!("dw      0x{op:08X}");
    let three = |name: &str| format!("{name:<7} {rd}, {rs}, {rt}");
    let shift_by = |name: &str| format!("{name:<7} {rd}, {rt}, {shift}");
    let shift_var = |name: &str| format!("{name:<7} {rd}, {rt}, {rs}");
    let immediate = |name: &str| format!("{name:<7} {rt}, {rs}, {signed}");
    let logical = |name: &str| format!("{name:<7} {rt}, {rs}, 0x{:X}", op & 0xFFFF);
    let memory = |name: &str| format!("{name:<7} {rt}, {signed}({rs})");
    let branch_one = |name: &str| format!("{name:<7} {rs}, 0x{target:08X}");
    match op >> 26 {
        0x00 => match op & 0x3F {
            _ if op == 0 => "nop".into(),
            0x00 => shift_by("sll"),
            0x02 => shift_by("srl"),
            0x03 => shift_by("sra"),
            0x04 => shift_var("sllv"),
            0x06 => shift_var("srlv"),
            0x07 => shift_var("srav"),
            0x08 => format!("jr      {rs}"),
            0x09 if rd_n == 31 => format!("jalr    {rs}"),
            0x09 => format!("jalr    {rd}, {rs}"),
            0x0C => format!("syscall 0x{:X}", op >> 6 & 0xF_FFFF),
            0x0D => format!("break   0x{:X}", op >> 6 & 0xF_FFFF),
            0x10 => format!("mfhi    {rd}"),
            0x11 => format!("mthi    {rs}"),
            0x12 => format!("mflo    {rd}"),
            0x13 => format!("mtlo    {rs}"),
            0x18 => format!("mult    {rs}, {rt}"),
            0x19 => format!("multu   {rs}, {rt}"),
            0x1A => format!("div     {rs}, {rt}"),
            0x1B => format!("divu    {rs}, {rt}"),
            0x20 => three("add"),
            0x21 if op >> 16 & 31 == 0 => format!("move    {rd}, {rs}"),
            0x21 => three("addu"),
            0x22 => three("sub"),
            0x23 => three("subu"),
            0x24 => three("and"),
            0x25 => three("or"),
            0x26 => three("xor"),
            0x27 => three("nor"),
            0x2A => three("slt"),
            0x2B => three("sltu"),
            _ => unknown(),
        },
        0x01 => match (op >> 16 & 0x1E == 0x10, op >> 16 & 1) {
            (false, 0) => branch_one("bltz"),
            (false, _) => branch_one("bgez"),
            (true, 0) => branch_one("bltzal"),
            (true, _) => branch_one("bgezal"),
        },
        0x02 => format!("j       0x{target:08X}"),
        0x03 => format!("jal     0x{target:08X}"),
        0x04 if op >> 16 & 0x3FF == 0 => format!("b       0x{target:08X}"),
        0x04 => format!("beq     {rs}, {rt}, 0x{target:08X}"),
        0x05 => format!("bne     {rs}, {rt}, 0x{target:08X}"),
        0x06 => branch_one("blez"),
        0x07 => branch_one("bgtz"),
        0x08 => immediate("addi"),
        0x09 if op >> 21 & 31 == 0 => format!("li      {rt}, {signed}"),
        0x09 => immediate("addiu"),
        0x0A => immediate("slti"),
        0x0B => immediate("sltiu"),
        0x0C => logical("andi"),
        0x0D => logical("ori"),
        0x0E => logical("xori"),
        0x0F => format!("lui     {rt}, 0x{:X}", op & 0xFFFF),
        0x10 => match op >> 21 & 31 {
            0x00 if rd_n < 16 => format!("mfc0    {rt}, {}", COP0[rd_n as usize]),
            0x04 if rd_n < 16 => format!("mtc0    {rt}, {}", COP0[rd_n as usize]),
            0x10.. if op & 0x3F == 0x10 => "rfe".into(),
            _ => unknown(),
        },
        0x12 => match op >> 21 & 31 {
            0x00 => format!("mfc2    {rt}, {}", gte_data(rd_n)),
            0x02 => format!("cfc2    {rt}, {}", gte_control(rd_n)),
            0x04 => format!("mtc2    {rt}, {}", gte_data(rd_n)),
            0x06 => format!("ctc2    {rt}, {}", gte_control(rd_n)),
            0x08 => format!("bc2{}    0x{target:08X}", if op >> 16 & 1 == 0 { 'f' } else { 't' }),
            0x10.. => gte_command(op),
            _ => unknown(),
        },
        0x20 => memory("lb"),
        0x21 => memory("lh"),
        0x22 => memory("lwl"),
        0x23 => memory("lw"),
        0x24 => memory("lbu"),
        0x25 => memory("lhu"),
        0x26 => memory("lwr"),
        0x28 => memory("sb"),
        0x29 => memory("sh"),
        0x2A => memory("swl"),
        0x2B => memory("sw"),
        0x2E => memory("swr"),
        0x32 => format!("lwc2    {}, {signed}({rs})", gte_data(op >> 16 & 31)),
        0x3A => format!("swc2    {}, {signed}({rs})", gte_data(op >> 16 & 31)),
        _ => unknown(),
    }
}

/// The names of the GTE's data registers.
pub const GTE_DATA: [&str; 32] = [
    "vxy0", "vz0", "vxy1", "vz1", "vxy2", "vz2", "rgbc", "otz", "ir0", "ir1", "ir2", "ir3", "sxy0", "sxy1", "sxy2",
    "sxyp", "sz0", "sz1", "sz2", "sz3", "rgb0", "rgb1", "rgb2", "res1", "mac0", "mac1", "mac2", "mac3", "irgb", "orgb",
    "lzcs", "lzcr",
];

/// The names of its control registers.
pub const GTE_CONTROL: [&str; 32] = [
    "rt11rt12", "rt13rt21", "rt22rt23", "rt31rt32", "rt33", "trx", "try", "trz", "l11l12", "l13l21", "l22l23",
    "l31l32", "l33", "rbk", "gbk", "bbk", "lr1lr2", "lr3lg1", "lg2lg3", "lb1lb2", "lb3", "rfc", "gfc", "bfc", "ofx",
    "ofy", "h", "dqa", "dqb", "zsf3", "zsf4", "flag",
];

fn gte_data(n: u32) -> &'static str {
    GTE_DATA[n as usize]
}

fn gte_control(n: u32) -> &'static str {
    GTE_CONTROL[n as usize]
}

fn gte_command(op: u32) -> String {
    let name = match op & 0x3F {
        0x01 => "rtps",
        0x06 => "nclip",
        0x0C => "op",
        0x10 => "dpcs",
        0x11 => "intpl",
        0x12 => "mvmva",
        0x13 => "ncds",
        0x14 => "cdp",
        0x16 => "ncdt",
        0x1B => "nccs",
        0x1C => "cc",
        0x1E => "ncs",
        0x20 => "nct",
        0x28 => "sqr",
        0x29 => "dcpl",
        0x2A => "dpct",
        0x2D => "avsz3",
        0x2E => "avsz4",
        0x30 => "rtpt",
        0x3D => "gpf",
        0x3E => "gpl",
        0x3F => "ncct",
        _ => return format!("cop2    0x{:07X}", op & 0x1FF_FFFF),
    };
    let mut text = format!("{name:<7} sf={}, lm={}", op >> 19 & 1, op >> 10 & 1);
    if name == "mvmva" {
        text += &format!(", mx={}, v={}, cv={}", op >> 17 & 3, op >> 15 & 3, op >> 13 & 3);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_as_text() {
        for (op, text) in [
            (0x0000_0000, "nop"),
            (0x3C08_0013, "lui     t0, 0x13"),
            (0xAFBF_0014, "sw      ra, 0x14(sp)"),
            (0x27BD_FFE8, "addiu   sp, sp, -0x18"),
            (0x1440_FFFD, "bne     v0, zero, 0x80010000"),
            (0x0320_F809, "jalr    t9"),
            (0x4A18_0001, "rtps    sf=1, lm=0"),
            (0x4080_6000, "mtc0    zero, sr"),
            (0x4200_0010, "rfe"),
            (0xFC00_0000, "dw      0xFC000000"),
        ] {
            assert_eq!(disassemble(0x8001_0008, op), text);
        }
    }
}
