//! Breakpoint conditions: a tiny expression language.
//!
//! ```text
//! A == $10 && [$0300] > 5 || (X & 0x80) != 0
//! ```
//! Operands: numbers (`$1F`, `0x1F`, `31`), registers `A X Y S P PC CYC`, memory `[addr]`
//! (one byte, side-effect free). Operators by precedence: `!` / unary `-`; `&` `|` `^` `+` `-`;
//! comparisons; `&&`; `||`.

use std::fmt;

/// Values an expression can read.
pub trait ExprEnv {
    fn reg(&self, r: Reg) -> i64;
    fn mem(&self, addr: u16) -> u8;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reg {
    A,
    X,
    Y,
    S,
    P,
    Pc,
    Cycles,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Num(i64),
    Reg(Reg),
    Mem(Box<Node>),
    Not(Box<Node>),
    Neg(Box<Node>),
    Bin(Op, Box<Node>, Box<Node>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    And,
    Or,
    Xor,
    Add,
    Sub,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    LAnd,
    LOr,
}

/// A parsed expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    root: Node,
    source: String,
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.source)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Num(i64),
    Ident(String),
    Sym(&'static str),
}

fn tokenize(s: &str) -> Result<Vec<Tok>, String> {
    const SYMS: [&str; 18] =
        ["&&", "||", "==", "!=", "<=", ">=", "<", ">", "!", "&", "|", "^", "+", "-", "(", ")", "[", "]"];
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    'outer: while i < b.len() {
        let c = b[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '$' || c.is_ascii_digit() {
            let (radix, start) = if c == '$' {
                (16, i + 1)
            } else if s[i..].starts_with("0x") || s[i..].starts_with("0X") {
                (16, i + 2)
            } else {
                (10, i)
            };
            let mut j = start;
            while j < b.len() && (b[j] as char).is_ascii_alphanumeric() {
                j += 1;
            }
            let v = i64::from_str_radix(&s[start..j], radix).map_err(|e| format!("bad number '{}': {e}", &s[i..j]))?;
            out.push(Tok::Num(v));
            i = j;
            continue;
        }
        if c.is_ascii_alphabetic() {
            let mut j = i;
            while j < b.len() && (b[j] as char).is_ascii_alphanumeric() {
                j += 1;
            }
            out.push(Tok::Ident(s[i..j].to_ascii_uppercase()));
            i = j;
            continue;
        }
        for sym in SYMS {
            if s[i..].starts_with(sym) {
                out.push(Tok::Sym(sym));
                i += sym.len();
                continue 'outer;
            }
        }
        return Err(format!("unexpected character '{c}'"));
    }
    Ok(out)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek_sym(&self) -> Option<&'static str> {
        match self.toks.get(self.pos) {
            Some(Tok::Sym(s)) => Some(s),
            _ => None,
        }
    }

    fn eat(&mut self, sym: &str) -> bool {
        if self.peek_sym() == Some(sym) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn binary(&mut self, ops: &[(&str, Op)], next: fn(&mut Self) -> Result<Node, String>) -> Result<Node, String> {
        let mut lhs = next(self)?;
        'again: loop {
            for &(sym, op) in ops {
                if self.eat(sym) {
                    let rhs = next(self)?;
                    lhs = Node::Bin(op, Box::new(lhs), Box::new(rhs));
                    continue 'again;
                }
            }
            return Ok(lhs);
        }
    }

    fn or(&mut self) -> Result<Node, String> {
        self.binary(&[("||", Op::LOr)], Self::and)
    }
    fn and(&mut self) -> Result<Node, String> {
        self.binary(&[("&&", Op::LAnd)], Self::cmp)
    }
    fn cmp(&mut self) -> Result<Node, String> {
        self.binary(
            &[("==", Op::Eq), ("!=", Op::Ne), ("<=", Op::Le), (">=", Op::Ge), ("<", Op::Lt), (">", Op::Gt)],
            Self::arith,
        )
    }
    fn arith(&mut self) -> Result<Node, String> {
        self.binary(&[("&", Op::And), ("|", Op::Or), ("^", Op::Xor), ("+", Op::Add), ("-", Op::Sub)], Self::unary)
    }
    fn unary(&mut self) -> Result<Node, String> {
        if self.eat("!") {
            return Ok(Node::Not(Box::new(self.unary()?)));
        }
        if self.eat("-") {
            return Ok(Node::Neg(Box::new(self.unary()?)));
        }
        self.atom()
    }
    fn atom(&mut self) -> Result<Node, String> {
        if self.eat("(") {
            let e = self.or()?;
            return if self.eat(")") { Ok(e) } else { Err("missing ')'".into()) };
        }
        if self.eat("[") {
            let e = self.or()?;
            return if self.eat("]") { Ok(Node::Mem(Box::new(e))) } else { Err("missing ']'".into()) };
        }
        match self.toks.get(self.pos).cloned() {
            Some(Tok::Num(v)) => {
                self.pos += 1;
                Ok(Node::Num(v))
            }
            Some(Tok::Ident(id)) => {
                self.pos += 1;
                let r = match id.as_str() {
                    "A" => Reg::A,
                    "X" => Reg::X,
                    "Y" => Reg::Y,
                    "S" | "SP" => Reg::S,
                    "P" => Reg::P,
                    "PC" => Reg::Pc,
                    "CYC" | "CYCLES" => Reg::Cycles,
                    _ => {
                        return Err(format!(
                            "unknown name '{id}': a condition sees the registers A X Y S P PC CYCLES and memory \
                             [addr], not the address or value of the access that stops a breakpoint"
                        ));
                    }
                };
                Ok(Node::Reg(r))
            }
            other => Err(format!("expected a value, found {other:?}")),
        }
    }
}

impl Expr {
    pub fn parse(src: &str) -> Result<Self, String> {
        let mut p = Parser { toks: tokenize(src)?, pos: 0 };
        let root = p.or()?;
        if p.pos != p.toks.len() {
            return Err(format!("unexpected trailing input: {:?}", &p.toks[p.pos..]));
        }
        Ok(Self { root, source: src.trim().to_string() })
    }

    pub fn eval(&self, env: &dyn ExprEnv) -> i64 {
        eval(&self.root, env)
    }

    pub fn is_true(&self, env: &dyn ExprEnv) -> bool {
        self.eval(env) != 0
    }
}

fn eval(n: &Node, env: &dyn ExprEnv) -> i64 {
    match n {
        Node::Num(v) => *v,
        Node::Reg(r) => env.reg(*r),
        Node::Mem(a) => i64::from(env.mem(eval(a, env) as u16)),
        Node::Not(a) => i64::from(eval(a, env) == 0),
        Node::Neg(a) => -eval(a, env),
        Node::Bin(op, a, b) => {
            let (x, y) = (eval(a, env), eval(b, env));
            match op {
                Op::And => x & y,
                Op::Or => x | y,
                Op::Xor => x ^ y,
                Op::Add => x + y,
                Op::Sub => x - y,
                Op::Eq => i64::from(x == y),
                Op::Ne => i64::from(x != y),
                Op::Lt => i64::from(x < y),
                Op::Le => i64::from(x <= y),
                Op::Gt => i64::from(x > y),
                Op::Ge => i64::from(x >= y),
                Op::LAnd => i64::from(x != 0 && y != 0),
                Op::LOr => i64::from(x != 0 || y != 0),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Env;
    impl ExprEnv for Env {
        fn reg(&self, r: Reg) -> i64 {
            match r {
                Reg::A => 0x10,
                Reg::X => 0x80,
                Reg::Pc => 0xC000,
                _ => 0,
            }
        }
        fn mem(&self, addr: u16) -> u8 {
            (addr & 0xFF) as u8
        }
    }

    #[test]
    fn evaluates() {
        let t = |s: &str| Expr::parse(s).unwrap().is_true(&Env);
        assert!(t("A == $10"));
        assert!(t("a==16 && [$0305] > 4"));
        assert!(!t("A != 0x10 || [5] < 5"));
        assert!(t("(X & 0x80) != 0"));
        assert!(t("PC >= $C000 && !(Y)"));
        assert!(t("[A + 1] == 17"));
        assert!(Expr::parse("A ==").is_err());
        assert!(Expr::parse("Q == 1").is_err());
        assert!(Expr::parse("[1").is_err());
    }

    #[test]
    fn unknown_name_lists_the_names_a_condition_can_use() {
        // `value` is what a stop reports for a write, which a condition cannot see.
        let err = Expr::parse("value == 0").err().unwrap();
        assert!(err.starts_with("unknown name 'VALUE'"), "{err}");
        for name in ["A X Y S P PC CYCLES", "[addr]"] {
            assert!(err.contains(name), "{err}");
        }
    }
}
