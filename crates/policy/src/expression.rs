//! The condition language rule rows use (part 12, Rule rows): small and free of side
//! effects. It reads named facts from a JSON snapshot and never runs code.
//!
//! Walking skeleton subset:
//!
//! ```text
//! expr    := and ("||" and)*
//! and     := cmp ("&&" cmp)*
//! cmp     := operand (("==" | "!=" | ">=" | "<=" | ">" | "<" | "contains") operand)?
//! operand := fact.path | "string" | 'string' | number | true | false
//! ```
//!
//! A fact that is missing reads as null, and a comparison with null is false, so a
//! row about a fact the snapshot lacks does not match.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Or(Vec<Expr>),
    And(Vec<Expr>),
    Cmp(Operand, Op, Operand),
    Truthy(Operand),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Operand {
    Fact(Vec<String>),
    Literal(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Ge,
    Le,
    Gt,
    Lt,
    Contains,
}

/// Parses a condition. The error says what was expected and where.
pub fn parse(source: &str) -> Result<Expr, String> {
    let tokens = tokenize(source)?;
    let mut parser = Parser { tokens, at: 0 };
    let expr = parser.or()?;
    match parser.tokens.get(parser.at) {
        None => Ok(expr),
        Some(extra) => Err(format!("unexpected `{extra}` at token {}", parser.at + 1)),
    }
}

impl Expr {
    pub fn eval(&self, facts: &Value) -> bool {
        match self {
            Self::Or(items) => items.iter().any(|e| e.eval(facts)),
            Self::And(items) => items.iter().all(|e| e.eval(facts)),
            Self::Truthy(operand) => operand.resolve(facts) == Value::Bool(true),
            Self::Cmp(left, op, right) => compare(&left.resolve(facts), *op, &right.resolve(facts)),
        }
    }
}

impl Operand {
    fn resolve(&self, facts: &Value) -> Value {
        match self {
            Self::Literal(value) => value.clone(),
            Self::Fact(path) => path
                .iter()
                .try_fold(facts, |node, key| node.get(key))
                .cloned()
                .unwrap_or(Value::Null),
        }
    }
}

fn compare(left: &Value, op: Op, right: &Value) -> bool {
    if left.is_null() || right.is_null() {
        return false;
    }
    match op {
        Op::Eq => left == right,
        Op::Ne => left != right,
        Op::Contains => match (left, right) {
            (Value::Array(items), needle) => items.contains(needle),
            (Value::String(hay), Value::String(needle)) => hay.contains(needle.as_str()),
            _ => false,
        },
        Op::Ge | Op::Le | Op::Gt | Op::Lt => match (left.as_f64(), right.as_f64()) {
            (Some(l), Some(r)) => match op {
                Op::Ge => l >= r,
                Op::Le => l <= r,
                Op::Gt => l > r,
                _ => l < r,
            },
            _ => false,
        },
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Str(String),
    Num(f64),
    Sym(&'static str),
}

impl std::fmt::Display for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Word(w) => f.write_str(w),
            Self::Str(s) => write!(f, "{s:?}"),
            Self::Num(n) => write!(f, "{n}"),
            Self::Sym(s) => f.write_str(s),
        }
    }
}

const SYMBOLS: [&str; 8] = ["&&", "||", "==", "!=", ">=", "<=", ">", "<"];

fn tokenize(source: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '"' || c == '\'' {
            let end = chars[i + 1..]
                .iter()
                .position(|&d| d == c)
                .ok_or_else(|| format!("unclosed string starting at column {}", i + 1))?;
            tokens.push(Token::Str(chars[i + 1..i + 1 + end].iter().collect()));
            i += end + 2;
        } else if let Some(sym) = SYMBOLS.iter().find(|s| {
            let next: String = chars[i..].iter().take(2).collect();
            next.starts_with(**s)
        }) {
            tokens.push(Token::Sym(sym));
            i += sym.len();
        } else if c.is_ascii_digit()
            || (c == '-' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let len = 1 + chars[i + 1..]
                .iter()
                .take_while(|d| d.is_ascii_digit() || **d == '.')
                .count();
            let text: String = chars[i..i + len].iter().collect();
            tokens.push(Token::Num(
                text.parse().map_err(|_| format!("bad number `{text}`"))?,
            ));
            i += len;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let len = chars[i..]
                .iter()
                .take_while(|d| d.is_ascii_alphanumeric() || **d == '_' || **d == '.')
                .count();
            tokens.push(Token::Word(chars[i..i + len].iter().collect()));
            i += len;
        } else {
            return Err(format!("unexpected character `{c}` at column {}", i + 1));
        }
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn eat(&mut self, sym: &str) -> bool {
        let hit = matches!(self.tokens.get(self.at), Some(Token::Sym(s)) if *s == sym)
            || matches!(self.tokens.get(self.at), Some(Token::Word(w)) if w == sym);
        if hit {
            self.at += 1;
        }
        hit
    }

    fn or(&mut self) -> Result<Expr, String> {
        let mut items = vec![self.and()?];
        while self.eat("||") {
            items.push(self.and()?);
        }
        Ok(if items.len() == 1 {
            items.remove(0)
        } else {
            Expr::Or(items)
        })
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut items = vec![self.cmp()?];
        while self.eat("&&") {
            items.push(self.cmp()?);
        }
        Ok(if items.len() == 1 {
            items.remove(0)
        } else {
            Expr::And(items)
        })
    }

    fn cmp(&mut self) -> Result<Expr, String> {
        let left = self.operand()?;
        let ops = [
            ("==", Op::Eq),
            ("!=", Op::Ne),
            (">=", Op::Ge),
            ("<=", Op::Le),
            (">", Op::Gt),
            ("<", Op::Lt),
            ("contains", Op::Contains),
        ];
        for (sym, op) in ops {
            if self.eat(sym) {
                return Ok(Expr::Cmp(left, op, self.operand()?));
            }
        }
        Ok(Expr::Truthy(left))
    }

    fn operand(&mut self) -> Result<Operand, String> {
        let token = self
            .tokens
            .get(self.at)
            .cloned()
            .ok_or("condition ends too early")?;
        self.at += 1;
        Ok(match token {
            Token::Str(s) => Operand::Literal(Value::String(s)),
            Token::Num(n) => Operand::Literal(serde_json::json!(n)),
            Token::Word(w) if w == "true" || w == "false" => {
                Operand::Literal(Value::Bool(w == "true"))
            }
            Token::Word(w) if w == "contains" => {
                return Err("`contains` needs a fact on its left".into());
            }
            Token::Word(w) => Operand::Fact(w.split('.').map(str::to_owned).collect()),
            Token::Sym(s) => return Err(format!("expected a fact or a value, found `{s}`")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn evaluates_the_skeleton_build_rule() {
        let expr =
            parse(r#"issue.repo == "luandro/guia-la" && issue.labels contains "factory:skeleton""#)
                .unwrap();
        let labelled =
            json!({"issue": {"repo": "luandro/guia-la", "labels": ["bug", "factory:skeleton"]}});
        let unlabelled = json!({"issue": {"repo": "luandro/guia-la", "labels": ["bug"]}});
        assert!(expr.eval(&labelled));
        assert!(!expr.eval(&unlabelled));
        assert!(!expr.eval(&json!({})), "missing facts never match");
    }

    #[test]
    fn numbers_and_or() {
        let expr = parse("sentry.users_per_hour >= 20 || issue.p1 == true").unwrap();
        assert!(expr.eval(&json!({"sentry": {"users_per_hour": 20}})));
        assert!(expr.eval(&json!({"issue": {"p1": true}})));
        assert!(!expr.eval(&json!({"sentry": {"users_per_hour": 19.5}})));
    }

    #[test]
    fn refuses_bad_conditions() {
        for bad in ["", "a ==", "a == 'x", "a ; b", "== 1", "a b"] {
            assert!(parse(bad).is_err(), "{bad:?} should not parse");
        }
    }
}
