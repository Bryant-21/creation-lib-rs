//! The `Expression` intrinsic's text (`UpAngle + (FrameTime * RotationRate)`) as a scalar expression over
//! registers. Most expressions are compiled by the editor into `<name>_GenertdVal_<n>` operations ahead of
//! the `Expression` operation, which then never runs; this covers the few left as text.

use std::collections::HashMap;

use super::vm::Regs;

#[derive(Clone, Debug)]
pub(super) enum Expr {
    Num(f32),
    Var(u32, usize),
    Neg(Box<Expr>),
    Bin(char, Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
    names: &'a HashMap<String, u32>,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.at < self.s.len() && self.s[self.at].is_ascii_whitespace() {
            self.at += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.s.get(self.at).copied()
    }
    fn expr(&mut self) -> Result<Expr, String> {
        let mut left = self.term()?;
        while let Some(c @ (b'+' | b'-')) = self.peek() {
            self.at += 1;
            left = Expr::Bin(c as char, Box::new(left), Box::new(self.term()?));
        }
        Ok(left)
    }
    fn term(&mut self) -> Result<Expr, String> {
        let mut left = self.unary()?;
        while let Some(c @ (b'*' | b'/' | b'%')) = self.peek() {
            self.at += 1;
            left = Expr::Bin(c as char, Box::new(left), Box::new(self.unary()?));
        }
        Ok(left)
    }
    fn unary(&mut self) -> Result<Expr, String> {
        if self.peek() == Some(b'-') {
            self.at += 1;
            return Ok(Expr::Neg(Box::new(self.unary()?)));
        }
        self.atom()
    }
    fn atom(&mut self) -> Result<Expr, String> {
        match self.peek().ok_or("unexpected end")? {
            b'(' => {
                self.at += 1;
                let e = self.expr()?;
                if self.peek() != Some(b')') {
                    return Err("missing )".into());
                }
                self.at += 1;
                Ok(e)
            }
            c if c.is_ascii_digit() || c == b'.' => {
                let start = self.at;
                while self.at < self.s.len() && (self.s[self.at].is_ascii_digit() || matches!(self.s[self.at], b'.' | b'e' | b'E')) {
                    self.at += 1;
                }
                if self.s.get(self.at) == Some(&b'f') {
                    self.at += 1;
                }
                let t = std::str::from_utf8(&self.s[start..self.at]).unwrap().trim_end_matches('f');
                t.parse().map(Expr::Num).map_err(|_| format!("bad number {t}"))
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = self.at;
                while self.at < self.s.len() && (self.s[self.at].is_ascii_alphanumeric() || self.s[self.at] == b'_') {
                    self.at += 1;
                }
                let name = std::str::from_utf8(&self.s[start..self.at]).unwrap().to_string();
                if self.peek() == Some(b'(') {
                    self.at += 1;
                    let mut args = Vec::new();
                    if self.peek() != Some(b')') {
                        loop {
                            args.push(self.expr()?);
                            match self.peek() {
                                Some(b',') => self.at += 1,
                                Some(b')') => break,
                                _ => return Err("bad call".into()),
                            }
                        }
                    }
                    self.at += 1;
                    return Ok(Expr::Call(name.to_ascii_lowercase(), args));
                }
                let mut lane = 0;
                if self.s.get(self.at) == Some(&b'.') {
                    lane = match self.s.get(self.at + 1) {
                        Some(b'x' | b'r') => 0,
                        Some(b'y' | b'g') => 1,
                        Some(b'z' | b'b') => 2,
                        Some(b'w' | b'a') => 3,
                        _ => return Err(format!("bad member of {name}")),
                    };
                    self.at += 2;
                }
                let uid = *self.names.get(&name).ok_or_else(|| format!("unknown variable {name}"))?;
                Ok(Expr::Var(uid, lane))
            }
            c => Err(format!("unexpected {}", c as char)),
        }
    }
}

impl Expr {
    pub(super) fn parse(text: &str, names: &HashMap<String, u32>) -> Result<Expr, String> {
        let mut p = Parser { s: text.as_bytes(), at: 0, names };
        let e = p.expr()?;
        match p.peek() {
            None => Ok(e),
            Some(c) => Err(format!("trailing {}", c as char)),
        }
    }

    pub(super) fn eval(&self, regs: &Regs) -> f32 {
        match self {
            Expr::Num(v) => *v,
            Expr::Var(uid, lane) => regs.get(*uid).map_or(0.0, |r| r[*lane]),
            Expr::Neg(e) => -e.eval(regs),
            Expr::Bin(op, a, b) => {
                let (a, b) = (a.eval(regs), b.eval(regs));
                match op {
                    '+' => a + b,
                    '-' => a - b,
                    '*' => a * b,
                    '/' if b != 0.0 => a / b,
                    '%' if b != 0.0 => a % b,
                    _ => 0.0,
                }
            }
            Expr::Call(name, args) => {
                let v: Vec<f32> = args.iter().map(|a| a.eval(regs)).collect();
                let a = |i: usize| v.get(i).copied().unwrap_or(0.0);
                match name.as_str() {
                    "sin" => a(0).sin(),
                    "cos" => a(0).cos(),
                    "tan" => a(0).tan(),
                    "abs" => a(0).abs(),
                    "sqrt" => a(0).max(0.0).sqrt(),
                    "floor" => a(0).floor(),
                    "ceil" => a(0).ceil(),
                    "frac" => a(0).fract(),
                    "exp" => a(0).exp(),
                    "log" => a(0).max(f32::MIN_POSITIVE).ln(),
                    "pow" => a(0).powf(a(1)),
                    "min" => a(0).min(a(1)),
                    "max" => a(0).max(a(1)),
                    "saturate" => a(0).clamp(0.0, 1.0),
                    "clamp" => a(0).max(a(1)).min(a(2)),
                    "lerp" => a(0) + (a(1) - a(0)) * a(2),
                    _ => 0.0,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_arithmetic_over_registers() {
        let names = HashMap::from([("UpAngle".to_string(), 1), ("FrameTime".to_string(), 2), ("RotationRate".to_string(), 3)]);
        let e = Expr::parse("UpAngle + (FrameTime * RotationRate)  ", &names).unwrap();
        let mut regs = Regs::new(4);
        regs.put(1, super::super::vm::scalar(1.0));
        regs.put(2, super::super::vm::scalar(0.5));
        regs.put(3, super::super::vm::scalar(4.0));
        assert_eq!(e.eval(&regs), 3.0);
        assert_eq!(Expr::parse("max(-2, 3) * 2", &names).unwrap().eval(&regs), 6.0);
        assert!(Expr::parse("Nope + 1", &names).is_err());
    }
}
