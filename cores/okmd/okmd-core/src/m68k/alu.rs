//! What operations make of their operands and the flags: nothing here touches the processor.

use super::decode::{Alu, Cond, Shift, Size};

/// The condition codes in the low byte of the status register.
pub const C: u8 = 1;
pub const V: u8 = 2;
pub const Z: u8 = 4;
pub const N: u8 = 8;
pub const X: u8 = 16;

fn flag(on: bool, flag: u8) -> u8 {
    if on { flag } else { 0 }
}

/// N and Z of `v`, whose bits above its size are 0.
pub fn nz(sz: Size, v: u32) -> u8 {
    flag(v & sz.sign() != 0, N) | flag(v == 0, Z)
}

/// `a + b + x`, with X, N, Z, V and C.
pub fn add(sz: Size, a: u32, b: u32, x: u32) -> (u32, u8) {
    let r = a.wrapping_add(b).wrapping_add(x) & sz.mask();
    let carry = (a & b | (a | b) & !r) & sz.sign() != 0;
    let overflow = (a ^ r) & (b ^ r) & sz.sign() != 0;
    (r, nz(sz, r) | flag(carry, C | X) | flag(overflow, V))
}

/// `a - b - x`, with X, N, Z, V and C.
pub fn sub(sz: Size, a: u32, b: u32, x: u32) -> (u32, u8) {
    let r = a.wrapping_sub(b).wrapping_sub(x) & sz.mask();
    let borrow = (!a & b | (!a | b) & r) & sz.sign() != 0;
    let overflow = (a ^ b) & (a ^ r) & sz.sign() != 0;
    (r, nz(sz, r) | flag(borrow, C | X) | flag(overflow, V))
}

/// `d op s`: the result, and the condition codes after it when they were `ccr`. A comparison
/// gives the difference, for its flags.
pub fn alu(op: Alu, sz: Size, d: u32, s: u32, ccr: u8) -> (u32, u8) {
    let logic = |r: u32| (r, ccr & X | nz(sz, r));
    match op {
        Alu::Add => add(sz, d, s, 0),
        Alu::Sub => sub(sz, d, s, 0),
        Alu::Cmp => {
            let (r, f) = sub(sz, d, s, 0);
            (r, ccr & X | f & !X)
        }
        Alu::And => logic(d & s),
        Alu::Or => logic(d | s),
        Alu::Eor => logic(d ^ s),
    }
}

/// ADDX and SUBX, which only ever clear Z.
pub fn extended(op: Alu, sz: Size, d: u32, s: u32, ccr: u8) -> (u32, u8) {
    let x = u32::from(ccr & X != 0);
    let (r, f) = if op == Alu::Add { add(sz, d, s, x) } else { sub(sz, d, s, x) };
    (r, f & !Z | if r == 0 { ccr & Z } else { 0 })
}

/// ABCD (`Alu::Add`) and SBCD: a binary operation, then a correction by 6 of each digit that
/// carried or, adding, is above 9. V tells that the correction changed the sign from 0 to 1
/// adding, and from 1 to 0 subtracting.
pub fn bcd(op: Alu, d: u32, s: u32, ccr: u8) -> (u32, u8) {
    let x = u32::from(ccr & X != 0);
    let (r, carry, overflow);
    if op == Alu::Add {
        let sum = d + s + x;
        let low = (d & 15) + (s & 15) + x > 9;
        let high = sum + if low { 6 } else { 0 } > 0x9F;
        let whole = sum + if low { 6 } else { 0 } + if high { 0x60 } else { 0 };
        r = whole & 0xFF;
        carry = high;
        overflow = !sum & whole & 0x80 != 0;
    } else {
        let difference = d.wrapping_sub(s).wrapping_sub(x);
        let low = (d & 15) < (s & 15) + x;
        let high = d < s + x;
        let whole = difference.wrapping_sub(if low { 6 } else { 0 } + if high { 0x60 } else { 0 });
        r = whole & 0xFF;
        // The correction of the low digit may borrow where the bytes did not.
        carry = high || d < s + x + if low { 6 } else { 0 };
        overflow = difference & !whole & 0x80 != 0;
    }
    let z = if r == 0 { ccr & Z } else { 0 };
    (r, z | flag(r & 0x80 != 0, N) | flag(carry, C | X) | flag(overflow, V))
}

/// Shifts and rotates `v` by `n`, 0-63.
pub fn shift(op: Shift, left: bool, sz: Size, v: u32, n: u32, ccr: u8) -> (u32, u8) {
    let bits = sz.bytes() * 8;
    let v = v & sz.mask();
    if n == 0 {
        let c = if op == Shift::Rox && ccr & X != 0 { C } else { 0 };
        return (v, ccr & X | c | nz(sz, v));
    }
    let wide = u64::from(v);
    let (r, carry, x, overflow);
    match (op, left) {
        (Shift::As | Shift::Ls, true) => {
            let whole = if n > 63 { 0 } else { wide << n };
            r = whole as u32 & sz.mask();
            carry = whole >> bits & 1 != 0;
            // V tells whether the sign bit took both values on the way.
            overflow = op == Shift::As && {
                let sign = i64::from((v as i32) << (32 - bits) >> (32 - bits));
                let kept = if n >= bits { 0 } else { sign << n };
                let back = if n >= bits { 0 } else { ((kept << (64 - bits)) >> (64 - bits)) >> n };
                back != sign
            };
            x = Some(carry);
        }
        (Shift::As, false) => {
            let sign = i64::from(sz.extend(v) as i32);
            r = (sign >> n) as u32 & sz.mask();
            carry = sign >> (n - 1) & 1 != 0;
            overflow = false;
            x = Some(carry);
        }
        (Shift::Ls, false) => {
            r = (wide >> n) as u32;
            carry = wide >> (n - 1) & 1 != 0;
            overflow = false;
            x = Some(carry);
        }
        (Shift::Ro, _) => {
            let by = n % bits;
            let by = if left { by } else { (bits - by) % bits };
            r = ((wide << by | wide >> (bits - by)) as u32) & sz.mask();
            carry = if left { r & 1 != 0 } else { r & sz.sign() != 0 };
            overflow = false;
            x = None;
        }
        (Shift::Rox, _) => {
            // X is one more bit, above the others.
            let all = bits + 1;
            let whole = wide | u64::from(ccr & X != 0) << bits;
            let by = n % all;
            let by = if left { by } else { (all - by) % all };
            let turned = (whole << by | whole >> (all - by)) & ((1 << all) - 1);
            r = turned as u32 & sz.mask();
            carry = turned >> bits & 1 != 0;
            overflow = false;
            x = Some(carry);
        }
    }
    let x = match x {
        Some(x) => flag(x, X),
        None => ccr & X,
    };
    (r, x | nz(sz, r) | flag(carry, C) | flag(overflow, V))
}

/// Whether `cond` holds with the condition codes `ccr`.
pub fn holds(cond: Cond, ccr: u8) -> bool {
    let c = ccr & C != 0;
    let v = ccr & V != 0;
    let z = ccr & Z != 0;
    let n = ccr & N != 0;
    match cond {
        Cond::T => true,
        Cond::F => false,
        Cond::Hi => !c && !z,
        Cond::Ls => c || z,
        Cond::Cc => !c,
        Cond::Cs => c,
        Cond::Ne => !z,
        Cond::Eq => z,
        Cond::Vc => !v,
        Cond::Vs => v,
        Cond::Pl => !n,
        Cond::Mi => n,
        Cond::Ge => n == v,
        Cond::Lt => n != v,
        Cond::Gt => !z && n == v,
        Cond::Le => z || n != v,
    }
}

/// Cycles that MULU takes after its operands, or MULS: 34 and 2 for each bit set, or for each
/// two neighbouring bits that differ.
pub fn mul_cycles(signed: bool, src: u32) -> u32 {
    let ones = if signed { (src ^ src << 1) & 0xFFFF } else { src & 0xFFFF };
    34 + 2 * ones.count_ones()
}

/// What a division leaves in its register, or `None` when the quotient does not fit.
pub fn div(signed: bool, dividend: u32, divisor: u32) -> Option<u32> {
    let (quotient, remainder);
    if signed {
        let (a, b) = (i64::from(dividend as i32), i64::from(divisor as u16 as i16));
        quotient = a / b;
        remainder = (a % b) as u32;
        if i16::try_from(quotient).is_err() {
            return None;
        }
    } else {
        let b = divisor & 0xFFFF;
        quotient = i64::from(dividend / b);
        remainder = dividend % b;
        if quotient > 0xFFFF {
            return None;
        }
    }
    Some(remainder << 16 | quotient as u32 & 0xFFFF)
}

/// Cycles that a division takes after its operands, up to its last prefetch. They follow the
/// quotient as it is made bit by bit.
pub fn div_cycles(signed: bool, dividend: u32, divisor: u32) -> u32 {
    if signed {
        let (a, b) = (dividend as i32, divisor as u16 as i16);
        let negative = u32::from(a < 0);
        let (a, d) = (a.unsigned_abs(), u32::from(b.unsigned_abs()));
        if a >> 16 >= d {
            return 2 * (6 + negative);
        }
        let quotient = a / d;
        // The top 15 bits of the quotient, one more step for each that is 0.
        let zeros = (!quotient & 0xFFFE).count_ones();
        let signs = match (negative != 0, b < 0) {
            (false, false) => 0,
            (false, true) => 1,
            (true, true) => 2,
            (true, false) => 3,
        };
        let steps = 58 + zeros + signs;
        return 2 * steps;
    }
    let divisor = (divisor & 0xFFFF) << 16;
    if dividend >= divisor {
        return 6;
    }
    let mut steps = 36;
    let mut rest = dividend;
    for _ in 0..15 {
        let top = rest >> 31 != 0;
        rest <<= 1;
        if top {
            rest = rest.wrapping_sub(divisor);
        } else if rest >= divisor {
            rest -= divisor;
            steps += 1;
        } else {
            steps += 2;
        }
    }
    2 * steps
}
