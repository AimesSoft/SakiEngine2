//! 安全表达式解析器与求值器（路线 A：零 Python 运行时，支持算术/布尔/比较/字符串/字典/列表/成员访问/内置函数）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ast::{BinOp, DollarStmt, Expr, UnaryOp};

#[derive(Debug, Error)]
pub enum ExprError {
    #[error("表达式语法错误（位置 {pos}）: {msg}")]
    Syntax { pos: usize, msg: String },
    #[error("表达式求值错误: {0}")]
    Eval(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<Value>),
    Dict(BTreeMap<String, Value>),
}

impl Value {
    pub fn is_truthy(&self) -> bool {
        match self {
            Value::None => false,
            Value::Bool(b) => *b,
            Value::Int(i) => *i != 0,
            Value::Float(f) => *f != 0.0 && !f.is_nan(),
            Value::Str(s) => !s.is_empty(),
            Value::List(v) => !v.is_empty(),
            Value::Dict(m) => !m.is_empty(),
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Value::Str(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Float(f) => Some(*f as i64),
            Value::Bool(b) => Some(if *b { 1 } else { 0 }),
            Value::Str(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    pub fn to_display_string(&self) -> String {
        match self {
            Value::None => "None".into(),
            Value::Bool(true) => "True".into(),
            Value::Bool(false) => "False".into(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) => {
                if f.fract() == 0.0 {
                    format!("{f:.1}")
                } else {
                    f.to_string()
                }
            }
            Value::Str(s) => s.clone(),
            Value::List(items) => {
                let inner: Vec<String> = items.iter().map(Value::to_display_string).collect();
                format!("[{}]", inner.join(", "))
            }
            Value::Dict(map) => {
                let inner: Vec<String> = map
                    .iter()
                    .map(|(k, v)| format!("{k}: {}", v.to_display_string()))
                    .collect();
                format!("{{{}}}", inner.join(", "))
            }
        }
    }
}

pub trait EvalContext {
    fn get_var(&self, path: &str) -> Value;
    fn call_func(
        &mut self,
        name: &str,
        args: Vec<Value>,
        kwargs: Vec<(String, Value)>,
    ) -> Result<Value, ExprError>;
}

#[derive(Debug, Clone, Default)]
pub struct MapEvalContext {
    pub vars: BTreeMap<String, Value>,
    pub persistent: BTreeMap<String, Value>,
}

impl EvalContext for MapEvalContext {
    fn get_var(&self, path: &str) -> Value {
        if let Some(p) = path.strip_prefix("persistent.") {
            return self.persistent.get(p).cloned().unwrap_or(Value::None);
        }
        self.vars.get(path).cloned().unwrap_or(Value::None)
    }

    fn call_func(
        &mut self,
        name: &str,
        args: Vec<Value>,
        _kwargs: Vec<(String, Value)>,
    ) -> Result<Value, ExprError> {
        match name {
            "str" => Ok(Value::Str(
                args.first()
                    .map(Value::to_display_string)
                    .unwrap_or_default(),
            )),
            "int" => Ok(Value::Int(
                args.first().and_then(Value::as_i64).unwrap_or(0),
            )),
            "float" => Ok(Value::Float(
                args.first().and_then(Value::as_f64).unwrap_or(0.0),
            )),
            "bool" => Ok(Value::Bool(
                args.first().map(Value::is_truthy).unwrap_or(false),
            )),
            "len" => {
                let n = match args.first() {
                    Some(Value::Str(s)) => s.chars().count(),
                    Some(Value::List(v)) => v.len(),
                    Some(Value::Dict(m)) => m.len(),
                    _ => 0,
                };
                Ok(Value::Int(n as i64))
            }
            "abs" => match args.first() {
                Some(Value::Int(i)) => Ok(Value::Int(i.abs())),
                Some(Value::Float(f)) => Ok(Value::Float(f.abs())),
                _ => Ok(Value::Int(0)),
            },
            "min" => {
                let v = args
                    .iter()
                    .filter_map(Value::as_f64)
                    .fold(f64::INFINITY, f64::min);
                Ok(Value::Float(if v.is_finite() { v } else { 0.0 }))
            }
            "max" => {
                let v = args
                    .iter()
                    .filter_map(Value::as_f64)
                    .fold(f64::NEG_INFINITY, f64::max);
                Ok(Value::Float(if v.is_finite() { v } else { 0.0 }))
            }
            "round" => {
                let v = args.first().and_then(Value::as_f64).unwrap_or(0.0);
                Ok(Value::Float(v.round()))
            }
            _ => Ok(Value::None),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Int(i64),
    Float(f64),
    Str(String),
    Ident(String),
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Dot,
    Plus,
    Minus,
    Star,
    Slash,
    SlashSlash,
    Percent,
    Eq,
    EqEq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    Eof,
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn bump_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek_char() {
            if ch.is_whitespace() {
                self.bump_char();
            } else if ch == '#' {
                while let Some(c) = self.bump_char() {
                    if c == '\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn tokenize(mut self) -> Result<Vec<(Tok, usize)>, ExprError> {
        let mut tokens = Vec::new();
        loop {
            self.skip_ws();
            let start = self.pos;
            let Some(ch) = self.peek_char() else {
                tokens.push((Tok::Eof, start));
                break;
            };
            // Raw / unicode string prefix r"...", u"...", f"..."
            if matches!(ch, 'r' | 'R' | 'u' | 'U' | 'b' | 'B') {
                let rest = &self.src[self.pos + 1..];
                if rest.starts_with('"') || rest.starts_with('\'') {
                    let is_raw = matches!(ch, 'r' | 'R');
                    self.bump_char();
                    let s = self.read_string(is_raw)?;
                    tokens.push((Tok::Str(s), start));
                    continue;
                }
            }
            if ch == '"' || ch == '\'' {
                let s = self.read_string(false)?;
                tokens.push((Tok::Str(s), start));
                continue;
            }
            if ch.is_ascii_digit()
                || (ch == '.'
                    && self
                        .src
                        .get(self.pos + 1..)
                        .and_then(|s| s.chars().next())
                        .is_some_and(|c| c.is_ascii_digit()))
            {
                let tok = self.read_number()?;
                tokens.push((tok, start));
                continue;
            }
            if ch == '_' || ch.is_alphabetic() {
                let mut end = self.pos;
                while let Some(c) = self.peek_char() {
                    if c == '_' || c.is_alphanumeric() {
                        self.bump_char();
                        end = self.pos;
                    } else {
                        break;
                    }
                }
                tokens.push((Tok::Ident(self.src[start..end].to_string()), start));
                continue;
            }
            self.bump_char();
            let next = self.peek_char();
            let tok = match (ch, next) {
                ('(', _) => Tok::LParen,
                (')', _) => Tok::RParen,
                ('[', _) => Tok::LBracket,
                (']', _) => Tok::RBracket,
                ('{', _) => Tok::LBrace,
                ('}', _) => Tok::RBrace,
                (',', _) => Tok::Comma,
                (':', _) => Tok::Colon,
                ('.', _) => Tok::Dot,
                ('+', Some('=')) => {
                    self.bump_char();
                    Tok::PlusEq
                }
                ('+', _) => Tok::Plus,
                ('-', Some('=')) => {
                    self.bump_char();
                    Tok::MinusEq
                }
                ('-', _) => Tok::Minus,
                ('*', Some('=')) => {
                    self.bump_char();
                    Tok::StarEq
                }
                ('*', _) => Tok::Star,
                ('/', Some('/')) => {
                    self.bump_char();
                    Tok::SlashSlash
                }
                ('/', Some('=')) => {
                    self.bump_char();
                    Tok::SlashEq
                }
                ('/', _) => Tok::Slash,
                ('%', _) => Tok::Percent,
                ('=', Some('=')) => {
                    self.bump_char();
                    Tok::EqEq
                }
                ('=', _) => Tok::Eq,
                ('!', Some('=')) => {
                    self.bump_char();
                    Tok::NotEq
                }
                ('<', Some('=')) => {
                    self.bump_char();
                    Tok::LtEq
                }
                ('<', _) => Tok::Lt,
                ('>', Some('=')) => {
                    self.bump_char();
                    Tok::GtEq
                }
                ('>', _) => Tok::Gt,
                _ => {
                    return Err(ExprError::Syntax {
                        pos: start,
                        msg: format!("未识别字符 '{ch}'"),
                    });
                }
            };
            tokens.push((tok, start));
        }
        Ok(tokens)
    }

    fn read_string(&mut self, is_raw: bool) -> Result<String, ExprError> {
        let start = self.pos;
        let quote = self.bump_char().unwrap();
        let triple = self.src[self.pos..].starts_with(&format!("{quote}{quote}"));
        if triple {
            self.bump_char();
            self.bump_char();
        }
        let mut out = String::new();
        while let Some(c) = self.bump_char() {
            if triple {
                if c == quote && self.src[self.pos..].starts_with(&format!("{quote}{quote}")) {
                    self.bump_char();
                    self.bump_char();
                    return Ok(out);
                }
                out.push(c);
            } else if c == quote {
                return Ok(out);
            } else if c == '\\' && !is_raw {
                let Some(esc) = self.bump_char() else {
                    break;
                };
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            } else {
                out.push(c);
            }
        }
        Err(ExprError::Syntax {
            pos: start,
            msg: "字符串未闭合".into(),
        })
    }

    fn read_number(&mut self) -> Result<Tok, ExprError> {
        let start = self.pos;
        let mut is_float = false;
        if self.src[self.pos..].starts_with("0x") || self.src[self.pos..].starts_with("0X") {
            self.pos += 2;
            while self
                .bytes
                .get(self.pos)
                .is_some_and(|b| b.is_ascii_hexdigit() || *b == b'_')
            {
                self.pos += 1;
            }
            let text = self.src[start + 2..self.pos].replace('_', "");
            let v = i64::from_str_radix(&text, 16).map_err(|e| ExprError::Syntax {
                pos: start,
                msg: e.to_string(),
            })?;
            return Ok(Tok::Int(v));
        }
        while let Some(c) = self.peek_char() {
            if c.is_ascii_digit() || c == '_' {
                self.bump_char();
            } else if c == '.' && !is_float {
                is_float = true;
                self.bump_char();
            } else if matches!(c, 'e' | 'E') {
                is_float = true;
                self.bump_char();
                if matches!(self.peek_char(), Some('+' | '-')) {
                    self.bump_char();
                }
            } else {
                break;
            }
        }
        let text = self.src[start..self.pos].replace('_', "");
        if is_float {
            let v = text.parse::<f64>().map_err(|e| ExprError::Syntax {
                pos: start,
                msg: e.to_string(),
            })?;
            Ok(Tok::Float(v))
        } else {
            let v = text.parse::<i64>().map_err(|e| ExprError::Syntax {
                pos: start,
                msg: e.to_string(),
            })?;
            Ok(Tok::Int(v))
        }
    }
}

struct Parser {
    tokens: Vec<(Tok, usize)>,
    idx: usize,
}

impl Parser {
    fn new(tokens: Vec<(Tok, usize)>) -> Self {
        Self { tokens, idx: 0 }
    }

    fn peek(&self) -> &Tok {
        &self.tokens[self.idx.min(self.tokens.len() - 1)].0
    }

    fn pos(&self) -> usize {
        self.tokens[self.idx.min(self.tokens.len() - 1)].1
    }

    fn bump(&mut self) -> Tok {
        let tok = self.peek().clone();
        if self.idx + 1 < self.tokens.len() {
            self.idx += 1;
        }
        tok
    }

    fn expect(&mut self, expected: &Tok) -> Result<(), ExprError> {
        if self.peek() == expected {
            self.bump();
            Ok(())
        } else {
            Err(ExprError::Syntax {
                pos: self.pos(),
                msg: format!("期望 {expected:?}，实际为 {:?}", self.peek()),
            })
        }
    }

    fn is_ident(&self, kw: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s == kw)
    }

    fn parse_dollar(&mut self) -> Result<DollarStmt, ExprError> {
        let left = self.parse_expr()?;
        match self.peek().clone() {
            Tok::Eq => {
                self.bump();
                let target = expr_to_target(&left).ok_or_else(|| ExprError::Syntax {
                    pos: self.pos(),
                    msg: "赋值左侧必须是变量或属性路径".into(),
                })?;
                let value = self.parse_expr()?;
                Ok(DollarStmt::Assign { target, value })
            }
            Tok::PlusEq | Tok::MinusEq | Tok::StarEq | Tok::SlashEq => {
                let op = match self.bump() {
                    Tok::PlusEq => BinOp::Add,
                    Tok::MinusEq => BinOp::Sub,
                    Tok::StarEq => BinOp::Mul,
                    _ => BinOp::Div,
                };
                let target = expr_to_target(&left).ok_or_else(|| ExprError::Syntax {
                    pos: self.pos(),
                    msg: "复合赋值左侧必须是变量或属性路径".into(),
                })?;
                let value = self.parse_expr()?;
                Ok(DollarStmt::AugAssign { target, op, value })
            }
            _ => Ok(DollarStmt::Expr(left)),
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, ExprError> {
        let first = self.parse_or()?;
        if self.is_ident("if") {
            self.bump();
            let cond = self.parse_or()?;
            if !self.is_ident("else") {
                return Err(ExprError::Syntax {
                    pos: self.pos(),
                    msg: "三元表达式缺少 else".into(),
                });
            }
            self.bump();
            let else_expr = self.parse_expr()?;
            return Ok(Expr::Ternary {
                condition: Box::new(cond),
                then_expr: Box::new(first),
                else_expr: Box::new(else_expr),
            });
        }
        Ok(first)
    }

    fn parse_or(&mut self) -> Result<Expr, ExprError> {
        let mut lhs = self.parse_and()?;
        while self.is_ident("or") {
            self.bump();
            let rhs = self.parse_and()?;
            lhs = Expr::Binary {
                op: BinOp::Or,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr, ExprError> {
        let mut lhs = self.parse_not()?;
        while self.is_ident("and") {
            self.bump();
            let rhs = self.parse_not()?;
            lhs = Expr::Binary {
                op: BinOp::And,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_not(&mut self) -> Result<Expr, ExprError> {
        if self.is_ident("not") {
            self.bump();
            let operand = self.parse_not()?;
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                operand: Box::new(operand),
            });
        }
        self.parse_cmp()
    }

    fn parse_cmp(&mut self) -> Result<Expr, ExprError> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek() {
                Tok::EqEq => Some(BinOp::Eq),
                Tok::NotEq => Some(BinOp::NotEq),
                Tok::Lt => Some(BinOp::Lt),
                Tok::LtEq => Some(BinOp::LtEq),
                Tok::Gt => Some(BinOp::Gt),
                Tok::GtEq => Some(BinOp::GtEq),
                Tok::Ident(s) if s == "in" => Some(BinOp::In),
                Tok::Ident(s) if s == "is" => {
                    self.bump();
                    if self.is_ident("not") {
                        self.bump();
                        let rhs = self.parse_add()?;
                        lhs = Expr::Binary {
                            op: BinOp::NotEq,
                            left: Box::new(lhs),
                            right: Box::new(rhs),
                        };
                    } else {
                        let rhs = self.parse_add()?;
                        lhs = Expr::Binary {
                            op: BinOp::Eq,
                            left: Box::new(lhs),
                            right: Box::new(rhs),
                        };
                    }
                    continue;
                }
                Tok::Ident(s) if s == "not" => {
                    if matches!(self.tokens.get(self.idx + 1), Some((Tok::Ident(n), _)) if n == "in")
                    {
                        self.bump();
                        self.bump();
                        let rhs = self.parse_add()?;
                        lhs = Expr::Binary {
                            op: BinOp::NotIn,
                            left: Box::new(lhs),
                            right: Box::new(rhs),
                        };
                        continue;
                    }
                    None
                }
                _ => None,
            };
            let Some(op) = op else { break };
            self.bump();
            let rhs = self.parse_add()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr, ExprError> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, ExprError> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Tok::Star => BinOp::Mul,
                Tok::Slash => BinOp::Div,
                Tok::SlashSlash => BinOp::FloorDiv,
                Tok::Percent => BinOp::Mod,
                _ => break,
            };
            self.bump();
            let rhs = self.parse_unary()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, ExprError> {
        match self.peek() {
            Tok::Minus => {
                self.bump();
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    operand: Box::new(self.parse_unary()?),
                })
            }
            Tok::Plus => {
                self.bump();
                Ok(Expr::Unary {
                    op: UnaryOp::Pos,
                    operand: Box::new(self.parse_unary()?),
                })
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, ExprError> {
        let mut expr = self.parse_primary()?;
        loop {
            match self.peek() {
                Tok::Dot => {
                    self.bump();
                    let Tok::Ident(attr) = self.bump() else {
                        return Err(ExprError::Syntax {
                            pos: self.pos(),
                            msg: "点号后期望属性名".into(),
                        });
                    };
                    expr = Expr::Attr {
                        object: Box::new(expr),
                        attr,
                    };
                }
                Tok::LBracket => {
                    self.bump();
                    let index = self.parse_expr()?;
                    self.expect(&Tok::RBracket)?;
                    expr = Expr::Index {
                        object: Box::new(expr),
                        index: Box::new(index),
                    };
                }
                Tok::LParen => {
                    self.bump();
                    let mut args = Vec::new();
                    let mut kwargs = Vec::new();
                    while *self.peek() != Tok::RParen && *self.peek() != Tok::Eof {
                        if let Tok::Ident(k) = self.peek().clone() {
                            if matches!(self.tokens.get(self.idx + 1), Some((Tok::Eq, _))) {
                                self.bump();
                                self.bump();
                                let val = self.parse_expr()?;
                                kwargs.push((k, val));
                            } else {
                                args.push(self.parse_expr()?);
                            }
                        } else {
                            args.push(self.parse_expr()?);
                        }
                        if *self.peek() == Tok::Comma {
                            self.bump();
                        } else {
                            break;
                        }
                    }
                    self.expect(&Tok::RParen)?;
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        args,
                        kwargs,
                    };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, ExprError> {
        let pos = self.pos();
        match self.bump() {
            Tok::Int(i) => Ok(Expr::Int(i)),
            Tok::Float(f) => Ok(Expr::Float(f)),
            Tok::Str(mut s) => {
                // Python 相邻字符串自动拼接
                while let Tok::Str(next_s) = self.peek().clone() {
                    self.bump();
                    s.push_str(&next_s);
                }
                Ok(Expr::Str(s))
            }
            Tok::Ident(s) => match s.as_str() {
                "None" => Ok(Expr::None),
                "True" => Ok(Expr::Bool(true)),
                "False" => Ok(Expr::Bool(false)),
                _ => Ok(Expr::Ident(s)),
            },
            Tok::LParen => {
                if *self.peek() == Tok::RParen {
                    self.bump();
                    return Ok(Expr::Tuple(Vec::new()));
                }
                let first = self.parse_expr()?;
                if *self.peek() == Tok::Comma {
                    let mut items = vec![first];
                    while *self.peek() == Tok::Comma {
                        self.bump();
                        if *self.peek() == Tok::RParen {
                            break;
                        }
                        items.push(self.parse_expr()?);
                    }
                    self.expect(&Tok::RParen)?;
                    Ok(Expr::Tuple(items))
                } else {
                    self.expect(&Tok::RParen)?;
                    Ok(first)
                }
            }
            Tok::LBracket => {
                let mut items = Vec::new();
                while *self.peek() != Tok::RBracket && *self.peek() != Tok::Eof {
                    items.push(self.parse_expr()?);
                    if *self.peek() == Tok::Comma {
                        self.bump();
                    } else {
                        break;
                    }
                }
                self.expect(&Tok::RBracket)?;
                Ok(Expr::List(items))
            }
            Tok::LBrace => {
                let mut pairs = Vec::new();
                while *self.peek() != Tok::RBrace && *self.peek() != Tok::Eof {
                    let k = self.parse_expr()?;
                    self.expect(&Tok::Colon)?;
                    let v = self.parse_expr()?;
                    pairs.push((k, v));
                    if *self.peek() == Tok::Comma {
                        self.bump();
                    } else {
                        break;
                    }
                }
                self.expect(&Tok::RBrace)?;
                Ok(Expr::Dict(pairs))
            }
            other => Err(ExprError::Syntax {
                pos,
                msg: format!("意外记号 {other:?}"),
            }),
        }
    }
}

pub fn expr_to_target(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(s) => Some(s.clone()),
        Expr::Attr { object, attr } => Some(format!("{}.{attr}", expr_to_target(object)?)),
        _ => None,
    }
}

pub fn parse_expr(src: &str) -> Result<Expr, ExprError> {
    let tokens = Lexer::new(src).tokenize()?;
    let mut parser = Parser::new(tokens);
    parser.parse_expr()
}

pub fn parse_dollar(src: &str) -> Result<DollarStmt, ExprError> {
    let tokens = Lexer::new(src).tokenize()?;
    let mut parser = Parser::new(tokens);
    parser.parse_dollar()
}

pub fn eval_expr(expr: &Expr, ctx: &mut dyn EvalContext) -> Result<Value, ExprError> {
    match expr {
        Expr::None => Ok(Value::None),
        Expr::Bool(b) => Ok(Value::Bool(*b)),
        Expr::Int(i) => Ok(Value::Int(*i)),
        Expr::Float(f) => Ok(Value::Float(*f)),
        Expr::Str(s) => Ok(Value::Str(s.clone())),
        Expr::Ident(name) => Ok(ctx.get_var(name)),
        Expr::Attr { .. } => {
            if let Some(path) = expr_to_target(expr) {
                Ok(ctx.get_var(&path))
            } else {
                Ok(Value::None)
            }
        }
        Expr::Index { object, index } => {
            let obj = eval_expr(object, ctx)?;
            let idx = eval_expr(index, ctx)?;
            match (obj, idx) {
                (Value::List(v), Value::Int(i)) => {
                    let i = if i < 0 {
                        (v.len() as i64 + i) as usize
                    } else {
                        i as usize
                    };
                    Ok(v.get(i).cloned().unwrap_or(Value::None))
                }
                (Value::Dict(m), Value::Str(k)) => Ok(m.get(&k).cloned().unwrap_or(Value::None)),
                _ => Ok(Value::None),
            }
        }
        Expr::List(items) | Expr::Tuple(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(eval_expr(item, ctx)?);
            }
            Ok(Value::List(out))
        }
        Expr::Dict(pairs) => {
            let mut map = BTreeMap::new();
            for (k, v) in pairs {
                let kv = eval_expr(k, ctx)?.to_display_string();
                let vv = eval_expr(v, ctx)?;
                map.insert(kv, vv);
            }
            Ok(Value::Dict(map))
        }
        Expr::Unary { op, operand } => {
            let v = eval_expr(operand, ctx)?;
            match op {
                UnaryOp::Not => Ok(Value::Bool(!v.is_truthy())),
                UnaryOp::Neg => match v {
                    Value::Int(i) => Ok(Value::Int(-i)),
                    Value::Float(f) => Ok(Value::Float(-f)),
                    _ => Err(ExprError::Eval("不能对非数值取负".into())),
                },
                UnaryOp::Pos => Ok(v),
            }
        }
        Expr::Binary { op, left, right } => {
            match op {
                BinOp::And => {
                    let l = eval_expr(left, ctx)?;
                    if !l.is_truthy() {
                        return Ok(l);
                    }
                    return eval_expr(right, ctx);
                }
                BinOp::Or => {
                    let l = eval_expr(left, ctx)?;
                    if l.is_truthy() {
                        return Ok(l);
                    }
                    return eval_expr(right, ctx);
                }
                _ => {}
            }
            let l = eval_expr(left, ctx)?;
            let r = eval_expr(right, ctx)?;
            eval_binary(*op, l, r)
        }
        Expr::Call {
            callee,
            args,
            kwargs,
        } => {
            let name = expr_to_target(callee)
                .ok_or_else(|| ExprError::Eval("不支持动态可调用表达式".into()))?;
            let mut eval_args = Vec::with_capacity(args.len());
            for a in args {
                eval_args.push(eval_expr(a, ctx)?);
            }
            let mut eval_kwargs = Vec::with_capacity(kwargs.len());
            for (k, v) in kwargs {
                eval_kwargs.push((k.clone(), eval_expr(v, ctx)?));
            }
            match name.as_str() {
                "_" => Ok(eval_args.into_iter().next().unwrap_or(Value::Str(String::new()))),
                "str" => Ok(Value::Str(
                    eval_args
                        .first()
                        .map(Value::to_display_string)
                        .unwrap_or_default(),
                )),
                "int" => Ok(Value::Int(
                    eval_args.first().and_then(Value::as_i64).unwrap_or(0),
                )),
                "float" => Ok(Value::Float(
                    eval_args.first().and_then(Value::as_f64).unwrap_or(0.0),
                )),
                "bool" => Ok(Value::Bool(
                    eval_args.first().map(Value::is_truthy).unwrap_or(false),
                )),
                "len" => Ok(Value::Int(match eval_args.first() {
                    Some(Value::Str(s)) => s.chars().count() as i64,
                    Some(Value::List(v)) => v.len() as i64,
                    Some(Value::Dict(m)) => m.len() as i64,
                    _ => 0,
                })),
                "max" => {
                    let mut best = None::<f64>;
                    for a in eval_args {
                        if let Some(v) = a.as_f64() {
                            best = Some(best.map_or(v, |b| b.max(v)));
                        }
                    }
                    Ok(Value::Float(best.unwrap_or(0.0)))
                }
                "min" => {
                    let mut best = None::<f64>;
                    for a in eval_args {
                        if let Some(v) = a.as_f64() {
                            best = Some(best.map_or(v, |b| b.min(v)));
                        }
                    }
                    Ok(Value::Float(best.unwrap_or(0.0)))
                }
                "SaturationMatrix" => {
                    let v = eval_args.first().and_then(Value::as_f64).unwrap_or(1.0);
                    Ok(Value::Str(format!("__mc__:sat={v}")))
                }
                "BrightnessMatrix" => {
                    let v = eval_args.first().and_then(Value::as_f64).unwrap_or(0.0);
                    Ok(Value::Str(format!("__mc__:bri={v}")))
                }
                "ContrastMatrix" => {
                    let v = eval_args.first().and_then(Value::as_f64).unwrap_or(1.0);
                    Ok(Value::Str(format!("__mc__:con={v}")))
                }
                "TintMatrix" => {
                    let s = eval_args
                        .first()
                        .map(Value::to_display_string)
                        .unwrap_or_else(|| "#ffffff".into());
                    Ok(Value::Str(format!("__mc__:tint={s}")))
                }
                _ => ctx.call_func(&name, eval_args, eval_kwargs),
            }
        }
        Expr::Ternary {
            condition,
            then_expr,
            else_expr,
        } => {
            if eval_expr(condition, ctx)?.is_truthy() {
                eval_expr(then_expr, ctx)
            } else {
                eval_expr(else_expr, ctx)
            }
        }
    }
}

pub fn eval_binary(op: BinOp, l: Value, r: Value) -> Result<Value, ExprError> {
    match op {
        BinOp::Add => match (l, r) {
            (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a + b)),
            (Value::Str(a), Value::Str(b)) => Ok(Value::Str(a + &b)),
            (a, b) => match (a.as_f64(), b.as_f64()) {
                (Some(x), Some(y)) => Ok(Value::Float(x + y)),
                _ => Ok(Value::Str(format!(
                    "{}{}",
                    a.to_display_string(),
                    b.to_display_string()
                ))),
            },
        },
        BinOp::Sub => match (l, r) {
            (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a - b)),
            (a, b) => Ok(Value::Float(
                a.as_f64().unwrap_or(0.0) - b.as_f64().unwrap_or(0.0),
            )),
        },
        BinOp::Mul => match (l, r) {
            (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a * b)),
            (Value::Str(a), Value::Str(b))
                if a.starts_with("__mc__:") && b.starts_with("__mc__:") =>
            {
                Ok(Value::Str(format!(
                    "{a};{}",
                    b.trim_start_matches("__mc__:")
                )))
            }
            (a, b) => Ok(Value::Float(
                a.as_f64().unwrap_or(0.0) * b.as_f64().unwrap_or(0.0),
            )),
        },
        BinOp::Div => {
            let denom = r.as_f64().unwrap_or(1.0);
            if denom == 0.0 {
                return Err(ExprError::Eval("除以零".into()));
            }
            Ok(Value::Float(l.as_f64().unwrap_or(0.0) / denom))
        }
        BinOp::FloorDiv => {
            let denom = r.as_f64().unwrap_or(1.0);
            if denom == 0.0 {
                return Err(ExprError::Eval("除以零".into()));
            }
            Ok(Value::Int((l.as_f64().unwrap_or(0.0) / denom).floor() as i64))
        }
        BinOp::Mod => match (l, r) {
            (Value::Int(a), Value::Int(b)) if b != 0 => Ok(Value::Int(a % b)),
            _ => Ok(Value::Int(0)),
        },
        BinOp::Eq => Ok(Value::Bool(values_eq(&l, &r))),
        BinOp::NotEq => Ok(Value::Bool(!values_eq(&l, &r))),
        BinOp::Lt => Ok(Value::Bool(
            l.as_f64().unwrap_or(0.0) < r.as_f64().unwrap_or(0.0),
        )),
        BinOp::LtEq => Ok(Value::Bool(
            l.as_f64().unwrap_or(0.0) <= r.as_f64().unwrap_or(0.0),
        )),
        BinOp::Gt => Ok(Value::Bool(
            l.as_f64().unwrap_or(0.0) > r.as_f64().unwrap_or(0.0),
        )),
        BinOp::GtEq => Ok(Value::Bool(
            l.as_f64().unwrap_or(0.0) >= r.as_f64().unwrap_or(0.0),
        )),
        BinOp::In | BinOp::NotIn => {
            let found = match (&l, &r) {
                (Value::Str(sub), Value::Str(s)) => s.contains(sub.as_str()),
                (item, Value::List(list)) => list.iter().any(|x| values_eq(item, x)),
                (Value::Str(k), Value::Dict(map)) => map.contains_key(k),
                _ => false,
            };
            Ok(Value::Bool(if op == BinOp::In { found } else { !found }))
        }
        BinOp::And | BinOp::Or => unreachable!(),
    }
}

fn values_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(x), Value::Float(y)) | (Value::Float(y), Value::Int(x)) => (*x as f64) == *y,
        _ => a == b,
    }
}
