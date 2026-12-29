//! Closed, statically typed expression language for `when`, `requires`, `fits`,
//! skill conditions, read conditions, and `${...}` templates.
//!
//! Grammar:
//! ```text
//! expr := or
//! or   := and ("||" and)*
//! and  := not ("&&" not)*
//! not  := "!" not | cmp
//! cmp  := term (("==" | "!=" | "<" | "<=" | ">" | ">=") term)?
//!       | term "in" "[" lit ("," lit)* "]"
//! term := lit | ref | call | "(" expr ")"
//! ref  := root ("." ident)* "?"?
//! call := ident "(" (expr ("," expr)*)? ")"
//! lit  := string | integer | "true" | "false"
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[cfg(all(not(feature = "full"), not(feature = "wasm-slim")))]
compile_error!("yunta-domain requires either the `full` or `wasm-slim` feature");

#[cfg(feature = "full")]
use globset::GlobBuilder;
#[cfg(feature = "full")]
use regex::Regex;
#[cfg(all(feature = "full", feature = "wasm-slim"))]
use regex_lite as _;
use thiserror::Error;

use crate::document::FindingSeverity;
use crate::id::OptionId;

/// Maximum expression nesting depth to prevent stack overflow on hostile inputs.
pub const MAX_EXPR_DEPTH: usize = 64;

/// Parsed expression AST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Lit(Literal),
    Ref(RefPath),
    Call {
        name: String,
        args: Vec<Expr>,
    },
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Cmp {
        op: CmpOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    InList {
        left: Box<Expr>,
        items: Vec<Literal>,
    },
}

/// Literal scalar inside an expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Str(String),
    Int(i64),
    Bool(bool),
}

/// Dotted reference path with optional trailing `?`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefPath {
    pub root: String,
    pub segments: Vec<String>,
    pub optional: bool,
}

impl fmt::Display for RefPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.root)?;
        for seg in &self.segments {
            write!(f, ".{seg}")?;
        }
        if self.optional {
            f.write_str("?")?;
        }
        Ok(())
    }
}

/// Binary comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Static type of an expression or reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprType {
    Bool,
    Int,
    Text,
    Enum(BTreeSet<String>),
    Paths,
    ListText,
    Document(crate::document::DocumentKind),
    Optional(Box<ExprType>),
}

impl ExprType {
    /// Returns the inner type if optional, otherwise `self`.
    pub fn unwrap_optional(&self) -> &Self {
        match self {
            Self::Optional(inner) => inner,
            other => other,
        }
    }

    /// Whether this type is statically optional.
    pub fn is_optional(&self) -> bool {
        matches!(self, Self::Optional(_))
    }
}

/// Runtime value of a typed expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprValue {
    Bool(bool),
    Int(i64),
    Text(String),
    Paths(Vec<String>),
    ListText(Vec<String>),
    /// Countable document payload (number of tasks or findings).
    DocumentCount(i64),
    /// Absent optional value (never coerced implicitly).
    Absent,
}

/// Three-valued outcome for gate `fits` expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitsOutcome {
    True,
    False,
    NotYetKnown,
}

/// Expression parse, type-check, or evaluation error.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExprError {
    #[error("expression parse error at byte {pos}: {message}")]
    Parse { pos: usize, message: String },
    #[error("expression type error: {0}")]
    Type(String),
    /// An excluded producer has no value for a strict operator.
    #[error("expression operand is absent")]
    AbsentOperand,
    #[error("expression evaluation error: {0}")]
    Eval(String),
}

/// Type environment queried by [`type_check_expr`].
pub trait TypeEnv {
    /// Resolves the static type of `path`, or `None` if unknown.
    fn resolve_ref(&self, path: &RefPath) -> Option<ExprType>;
}

/// Runtime value environment queried by [`eval_expr`] and [`eval_fits`].
pub trait ValueEnv {
    /// Resolves a reference to `Some(value)` if known, or `None` if not yet produced.
    fn get_ref(&self, path: &RefPath) -> Option<ExprValue>;

    /// Counts open findings at `min_severity` or higher, or `None` while nobody can say.
    fn open_findings(&self, min_severity: FindingSeverity) -> Option<i64>;
}

/// Simple map-backed [`ValueEnv`] for evaluation and tests.
#[derive(Debug, Default, Clone)]
pub struct MapValueEnv {
    pub values: BTreeMap<String, ExprValue>,
    pub findings: Vec<FindingSeverity>,
    /// A skipped producer has no outputs, including exports whose names only
    /// become available when a call starts.
    pub absent_nodes: BTreeSet<String>,
}

impl ValueEnv for MapValueEnv {
    fn get_ref(&self, path: &RefPath) -> Option<ExprValue> {
        if path.root == "nodes"
            && path
                .segments
                .first()
                .is_some_and(|id| self.absent_nodes.contains(id))
        {
            return Some(ExprValue::Absent);
        }
        let full = path.to_string();
        if let Some(val) = self.values.get(&full) {
            return Some(val.clone());
        }
        let bare = full.strip_suffix('?').unwrap_or(&full);
        if let Some(val) = self.values.get(bare) {
            return Some(val.clone());
        }
        if path.root != "nodes"
            && (path.optional || matches!(path.root.as_str(), "work_item" | "attributes"))
        {
            return Some(ExprValue::Absent);
        }
        None
    }

    fn open_findings(&self, min_severity: FindingSeverity) -> Option<i64> {
        let count = self
            .findings
            .iter()
            .filter(|&&sev| sev >= min_severity)
            .count();
        Some(i64::try_from(count).unwrap_or(i64::MAX))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Ident(String),
    Str(String),
    Int(i64),
    Or,
    And,
    Bang,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Dot,
    Question,
}

#[derive(Debug, Clone)]
struct Token {
    pos: usize,
    kind: TokenKind,
}

fn lex(input: &str) -> Result<Vec<Token>, ExprError> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while let Some(&b) = bytes.get(i) {
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let pos = i;
        match b {
            b'(' => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::LParen,
                });
                i += 1;
            }
            b')' => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::RParen,
                });
                i += 1;
            }
            b'[' => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::LBracket,
                });
                i += 1;
            }
            b']' => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::RBracket,
                });
                i += 1;
            }
            b',' => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::Comma,
                });
                i += 1;
            }
            b'.' => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::Dot,
                });
                i += 1;
            }
            b'?' => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::Question,
                });
                i += 1;
            }
            b'|' if bytes.get(i + 1) == Some(&b'|') => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::Or,
                });
                i += 2;
            }
            b'&' if bytes.get(i + 1) == Some(&b'&') => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::And,
                });
                i += 2;
            }
            b'=' if bytes.get(i + 1) == Some(&b'=') => {
                tokens.push(Token {
                    pos,
                    kind: TokenKind::Eq,
                });
                i += 2;
            }
            b'!' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    tokens.push(Token {
                        pos,
                        kind: TokenKind::Ne,
                    });
                    i += 2;
                } else {
                    tokens.push(Token {
                        pos,
                        kind: TokenKind::Bang,
                    });
                    i += 1;
                }
            }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    tokens.push(Token {
                        pos,
                        kind: TokenKind::Le,
                    });
                    i += 2;
                } else {
                    tokens.push(Token {
                        pos,
                        kind: TokenKind::Lt,
                    });
                    i += 1;
                }
            }
            b'>' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    tokens.push(Token {
                        pos,
                        kind: TokenKind::Ge,
                    });
                    i += 2;
                } else {
                    tokens.push(Token {
                        pos,
                        kind: TokenKind::Gt,
                    });
                    i += 1;
                }
            }
            b'"' | b'\'' => {
                let quote = b;
                i += 1;
                let mut buf = String::new();
                let mut closed = false;
                while let Some(&c) = bytes.get(i) {
                    if c == b'\\' {
                        i += 1;
                        let Some(&esc) = bytes.get(i) else {
                            return Err(ExprError::Parse {
                                pos,
                                message: "unterminated escape in string literal".to_string(),
                            });
                        };
                        match esc {
                            b'n' => buf.push('\n'),
                            b't' => buf.push('\t'),
                            b'r' => buf.push('\r'),
                            b'\\' => buf.push('\\'),
                            b'"' => buf.push('"'),
                            b'\'' => buf.push('\''),
                            other => buf.push(other as char),
                        }
                        i += 1;
                    } else if c == quote {
                        i += 1;
                        closed = true;
                        break;
                    } else {
                        let Some(ch) = input.get(i..).and_then(|s| s.chars().next()) else {
                            break;
                        };
                        buf.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(ExprError::Parse {
                        pos,
                        message: "unterminated string literal".to_string(),
                    });
                }
                tokens.push(Token {
                    pos,
                    kind: TokenKind::Str(buf),
                });
            }
            b'-' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                let start = i;
                i += 1;
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                let slice = input.get(start..i).unwrap_or("");
                let v = slice.parse::<i64>().map_err(|_| ExprError::Parse {
                    pos,
                    message: format!("invalid integer literal `{slice}`"),
                })?;
                tokens.push(Token {
                    pos,
                    kind: TokenKind::Int(v),
                });
            }
            c if c.is_ascii_digit() => {
                let start = i;
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                let slice = input.get(start..i).unwrap_or("");
                let v = slice.parse::<i64>().map_err(|_| ExprError::Parse {
                    pos,
                    message: format!("invalid integer literal `{slice}`"),
                })?;
                tokens.push(Token {
                    pos,
                    kind: TokenKind::Int(v),
                });
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while bytes.get(i).is_some_and(|ch| {
                    ch.is_ascii_alphanumeric() || *ch == b'_' || *ch == b'-' || *ch == b'/'
                }) {
                    i += 1;
                }
                let slice = input.get(start..i).unwrap_or("");
                tokens.push(Token {
                    pos,
                    kind: TokenKind::Ident(slice.to_string()),
                });
            }
            other => {
                return Err(ExprError::Parse {
                    pos,
                    message: format!("unexpected character `{}`", other as char),
                });
            }
        }
    }

    Ok(tokens)
}

struct ExprParser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl ExprParser {
    fn enter(&mut self, pos: usize) -> Result<(), ExprError> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            return Err(ExprError::Parse {
                pos,
                message: format!("expression nesting depth exceeds limit ({MAX_EXPR_DEPTH})"),
            });
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn bump(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned()?;
        self.pos += 1;
        Some(tok)
    }

    fn parse_or(&mut self) -> Result<Expr, ExprError> {
        let mut left = self.parse_and()?;
        while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Or)) {
            self.bump();
            let right = self.parse_and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, ExprError> {
        let mut left = self.parse_not()?;
        while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::And)) {
            self.bump();
            let right = self.parse_not()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr, ExprError> {
        if let Some(tok) = self.peek().cloned() {
            if matches!(tok.kind, TokenKind::Bang) {
                self.bump();
                self.enter(tok.pos)?;
                let res = self.parse_not();
                self.leave();
                return Ok(Expr::Not(Box::new(res?)));
            }
        }
        self.parse_cmp()
    }

    fn parse_cmp(&mut self) -> Result<Expr, ExprError> {
        let left = self.parse_term()?;
        if let Some(tok) = self.peek() {
            let op = match &tok.kind {
                TokenKind::Eq => Some(CmpOp::Eq),
                TokenKind::Ne => Some(CmpOp::Ne),
                TokenKind::Lt => Some(CmpOp::Lt),
                TokenKind::Le => Some(CmpOp::Le),
                TokenKind::Gt => Some(CmpOp::Gt),
                TokenKind::Ge => Some(CmpOp::Ge),
                TokenKind::Ident(s) if s == "in" => {
                    self.bump();
                    return self.parse_in_list(left);
                }
                _ => None,
            };
            if let Some(op) = op {
                self.bump();
                let right = self.parse_term()?;
                return Ok(Expr::Cmp {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                });
            }
        }
        Ok(left)
    }

    fn parse_in_list(&mut self, left: Expr) -> Result<Expr, ExprError> {
        let open_pos = self.peek().map_or(0, |t| t.pos);
        match self.bump() {
            Some(Token {
                kind: TokenKind::LBracket,
                ..
            }) => {}
            _ => {
                return Err(ExprError::Parse {
                    pos: open_pos,
                    message: "expected `[` after `in`".to_string(),
                });
            }
        }
        let mut items = Vec::new();
        loop {
            let lit = self.parse_literal()?;
            items.push(lit);
            match self.peek().map(|t| &t.kind) {
                Some(TokenKind::Comma) => {
                    self.bump();
                }
                Some(TokenKind::RBracket) => {
                    self.bump();
                    break;
                }
                _ => {
                    let p = self.peek().map_or(open_pos, |t| t.pos);
                    return Err(ExprError::Parse {
                        pos: p,
                        message: "expected `,` or `]` in `in [...]` list".to_string(),
                    });
                }
            }
        }
        Ok(Expr::InList {
            left: Box::new(left),
            items,
        })
    }

    fn parse_literal(&mut self) -> Result<Literal, ExprError> {
        let tok = self.bump().ok_or_else(|| ExprError::Parse {
            pos: 0,
            message: "expected literal".to_string(),
        })?;
        match tok.kind {
            TokenKind::Str(s) => Ok(Literal::Str(s)),
            TokenKind::Int(i) => Ok(Literal::Int(i)),
            TokenKind::Ident(s) if s == "true" => Ok(Literal::Bool(true)),
            TokenKind::Ident(s) if s == "false" => Ok(Literal::Bool(false)),
            _ => Err(ExprError::Parse {
                pos: tok.pos,
                message: "expected string, integer, or boolean literal".to_string(),
            }),
        }
    }

    fn parse_term(&mut self) -> Result<Expr, ExprError> {
        let tok = self.bump().ok_or_else(|| ExprError::Parse {
            pos: 0,
            message: "unexpected end of expression".to_string(),
        })?;
        match tok.kind {
            TokenKind::Str(s) => Ok(Expr::Lit(Literal::Str(s))),
            TokenKind::Int(i) => Ok(Expr::Lit(Literal::Int(i))),
            TokenKind::LParen => {
                self.enter(tok.pos)?;
                let inner = self.parse_or();
                self.leave();
                let inner = inner?;
                match self.bump() {
                    Some(Token {
                        kind: TokenKind::RParen,
                        ..
                    }) => Ok(inner),
                    other => Err(ExprError::Parse {
                        pos: other.map_or(tok.pos, |t| t.pos),
                        message: "expected closing `)`".to_string(),
                    }),
                }
            }
            TokenKind::Ident(name) => {
                if name == "true"
                    && !matches!(
                        self.peek().map(|t| &t.kind),
                        Some(TokenKind::Dot | TokenKind::LParen)
                    )
                {
                    return Ok(Expr::Lit(Literal::Bool(true)));
                }
                if name == "false"
                    && !matches!(
                        self.peek().map(|t| &t.kind),
                        Some(TokenKind::Dot | TokenKind::LParen)
                    )
                {
                    return Ok(Expr::Lit(Literal::Bool(false)));
                }
                if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::LParen)) {
                    self.bump();
                    self.enter(tok.pos)?;
                    let mut args = Vec::new();
                    if !matches!(self.peek().map(|t| &t.kind), Some(TokenKind::RParen)) {
                        loop {
                            let arg = self.parse_or();
                            let Ok(arg) = arg else {
                                self.leave();
                                return arg;
                            };
                            args.push(arg);
                            match self.peek().map(|t| &t.kind) {
                                Some(TokenKind::Comma) => {
                                    self.bump();
                                }
                                Some(TokenKind::RParen) => break,
                                _ => {
                                    self.leave();
                                    let p = self.peek().map_or(tok.pos, |t| t.pos);
                                    return Err(ExprError::Parse {
                                        pos: p,
                                        message: "expected `,` or `)` in function call".to_string(),
                                    });
                                }
                            }
                        }
                    }
                    self.bump();
                    self.leave();
                    return Ok(Expr::Call { name, args });
                }
                let mut segments = Vec::new();
                while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Dot)) {
                    self.bump();
                    match self.bump() {
                        Some(Token {
                            kind: TokenKind::Ident(seg),
                            ..
                        }) => segments.push(seg),
                        other => {
                            return Err(ExprError::Parse {
                                pos: other.map_or(tok.pos, |t| t.pos),
                                message: "expected identifier after `.`".to_string(),
                            });
                        }
                    }
                }
                let optional = if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Question))
                {
                    self.bump();
                    true
                } else {
                    false
                };
                Ok(Expr::Ref(RefPath {
                    root: name,
                    segments,
                    optional,
                }))
            }
            _ => Err(ExprError::Parse {
                pos: tok.pos,
                message: "unexpected token in expression".to_string(),
            }),
        }
    }
}

/// Parses an expression string into an [`Expr`] AST.
pub fn parse_expr(input: &str) -> Result<Expr, ExprError> {
    let tokens = lex(input)?;
    let mut parser = ExprParser {
        tokens,
        pos: 0,
        depth: 0,
    };
    let expr = parser.parse_or()?;
    if let Some(extra) = parser.peek() {
        return Err(ExprError::Parse {
            pos: extra.pos,
            message: "unexpected trailing token in expression".to_string(),
        });
    }
    Ok(expr)
}

/// Collects every [`RefPath`] referenced anywhere inside `expr`.
pub fn collect_refs(expr: &Expr, out: &mut Vec<RefPath>) {
    match expr {
        Expr::Lit(_) => {}
        Expr::Ref(path) => out.push(path.clone()),
        Expr::Call { args, .. } => {
            for arg in args {
                collect_refs(arg, out);
            }
        }
        Expr::Not(inner) => collect_refs(inner, out),
        Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Cmp {
            left: a, right: b, ..
        } => {
            collect_refs(a, out);
            collect_refs(b, out);
        }
        Expr::InList { left, .. } => collect_refs(left, out),
    }
}

/// Returns `true` iff `expr` contains a real AST call to `open(...)`.
pub fn expr_calls_open(expr: &Expr) -> bool {
    match expr {
        Expr::Call { name, args } => name == "open" || args.iter().any(expr_calls_open),
        Expr::Not(inner) => expr_calls_open(inner),
        Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Cmp {
            left: a, right: b, ..
        } => expr_calls_open(a) || expr_calls_open(b),
        Expr::InList { left, .. } => expr_calls_open(left),
        Expr::Lit(_) | Expr::Ref(_) => false,
    }
}

/// Finds the closing `}` of a `${...}` template starting right after `${`,
/// respecting single- and double-quoted string literals (with `\` escapes) and nested braces.
fn find_template_close(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut brace_depth = 0usize;
    let mut quote: Option<u8> = None;
    while let Some(&b) = bytes.get(i) {
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'{' => brace_depth += 1,
            b'}' => {
                if brace_depth == 0 {
                    return Some(i);
                }
                brace_depth -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Extracts all `${...}` template expressions with their byte ranges `(open_dollar, close_exclusive, expr)`.
pub fn extract_template_spans(text: &str) -> Result<Vec<(usize, usize, Expr)>, ExprError> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    while let Some(rel) = text.get(idx..).and_then(|s| s.find("${")) {
        let open = idx + rel;
        let start = open + 2;
        let Some(end) = find_template_close(text, start) else {
            return Err(ExprError::Parse {
                pos: start,
                message: "unterminated `${...}` template".to_string(),
            });
        };
        let inner = text.get(start..end).unwrap_or("");
        out.push((open, end + 1, parse_expr(inner)?));
        idx = end + 1;
    }
    Ok(out)
}

/// Extracts all `${...}` template expressions inside a string (for prompt templates and naming templates).
pub fn extract_templates(text: &str) -> Result<Vec<Expr>, ExprError> {
    Ok(extract_template_spans(text)?
        .into_iter()
        .map(|(_, _, expr)| expr)
        .collect())
}

/// Statically type-checks `expr` against `env`, enforcing the closed function set,
/// strict option validation on gates, static regex validation, and no implicit null coercions.
pub fn type_check_expr(expr: &Expr, env: &dyn TypeEnv) -> Result<ExprType, ExprError> {
    match expr {
        Expr::Lit(Literal::Bool(_)) => Ok(ExprType::Bool),
        Expr::Lit(Literal::Int(_)) => Ok(ExprType::Int),
        Expr::Lit(Literal::Str(_)) => Ok(ExprType::Text),
        Expr::Ref(path) => {
            let ty = env
                .resolve_ref(path)
                .ok_or_else(|| ExprError::Type(format!("unknown reference `{path}`")))?;
            if path.optional {
                Ok(match ty {
                    ExprType::Optional(inner) => ExprType::Optional(inner),
                    other => ExprType::Optional(Box::new(other)),
                })
            } else {
                Ok(ty)
            }
        }
        Expr::Not(inner) => {
            let t = type_check_expr(inner, env)?;
            if t != ExprType::Bool {
                return Err(ExprError::Type("`!` requires a `bool` operand".to_string()));
            }
            Ok(ExprType::Bool)
        }
        Expr::And(a, b) | Expr::Or(a, b) => {
            let ta = type_check_expr(a, env)?;
            let tb = type_check_expr(b, env)?;
            if ta != ExprType::Bool || tb != ExprType::Bool {
                return Err(ExprError::Type(
                    "logical `&&` and `||` require `bool` operands".to_string(),
                ));
            }
            Ok(ExprType::Bool)
        }
        Expr::Cmp { op, left, right } => {
            let tl = type_check_expr(left, env)?;
            let tr = type_check_expr(right, env)?;
            if tl.is_optional() || tr.is_optional() {
                return Err(ExprError::Type(
                    "optional values cannot be compared directly; use `present()` or `coalesce()`"
                        .to_string(),
                ));
            }
            match op {
                CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {
                    if tl != ExprType::Int || tr != ExprType::Int {
                        return Err(ExprError::Type(
                            "ordering comparisons (`<`, `<=`, `>`, `>=`) require `int` operands"
                                .to_string(),
                        ));
                    }
                }
                CmpOp::Eq | CmpOp::Ne => {
                    check_equality_types(&tl, left, &tr, right)?;
                }
            }
            Ok(ExprType::Bool)
        }
        Expr::InList { left, items } => {
            let tl = type_check_expr(left, env)?;
            if tl.is_optional() {
                return Err(ExprError::Type(
                    "optional value cannot be used with `in`; use `coalesce()`".to_string(),
                ));
            }
            for item in items {
                match (&tl, item) {
                    (ExprType::Enum(allowed), Literal::Str(s)) => {
                        if !allowed.contains(s) {
                            return Err(ExprError::Type(format!(
                                "`{s}` is not a valid option (expected one of: {})",
                                allowed.iter().cloned().collect::<Vec<_>>().join(", ")
                            )));
                        }
                    }
                    (ExprType::Text, Literal::Str(_))
                    | (ExprType::Int, Literal::Int(_))
                    | (ExprType::Bool, Literal::Bool(_)) => {}
                    _ => {
                        return Err(ExprError::Type(
                            "`in [...]` item type does not match left operand".to_string(),
                        ));
                    }
                }
            }
            Ok(ExprType::Bool)
        }
        Expr::Call { name, args } => type_check_call(name, args, env),
    }
}

fn check_equality_types(
    tl: &ExprType,
    left: &Expr,
    tr: &ExprType,
    right: &Expr,
) -> Result<(), ExprError> {
    match (tl, tr) {
        (ExprType::Bool, ExprType::Bool)
        | (ExprType::Int, ExprType::Int)
        | (ExprType::Text, ExprType::Text) => Ok(()),
        (ExprType::Enum(allowed), ExprType::Text) => {
            if let Expr::Lit(Literal::Str(val)) = right {
                if !allowed.contains(val) {
                    return Err(ExprError::Type(format!(
                        "option `{val}` does not exist (valid options: {})",
                        allowed.iter().cloned().collect::<Vec<_>>().join(", ")
                    )));
                }
            }
            Ok(())
        }
        (ExprType::Text, ExprType::Enum(allowed)) => {
            if let Expr::Lit(Literal::Str(val)) = left {
                if !allowed.contains(val) {
                    return Err(ExprError::Type(format!(
                        "option `{val}` does not exist (valid options: {})",
                        allowed.iter().cloned().collect::<Vec<_>>().join(", ")
                    )));
                }
            }
            Ok(())
        }
        (ExprType::Enum(a), ExprType::Enum(b)) if a == b => Ok(()),
        _ => Err(ExprError::Type(
            "cannot compare values of incompatible types".to_string(),
        )),
    }
}

fn type_check_call(name: &str, args: &[Expr], env: &dyn TypeEnv) -> Result<ExprType, ExprError> {
    match name {
        "matches" => {
            let (Some(p), Some(g)) = (args.first(), args.get(1)) else {
                return Err(ExprError::Type(
                    "`matches(paths, glob)` expects 2 arguments".to_string(),
                ));
            };
            if args.len() != 2 {
                return Err(ExprError::Type(
                    "`matches(paths, glob)` expects 2 arguments".to_string(),
                ));
            }
            if type_check_expr(p, env)? != ExprType::Paths {
                return Err(ExprError::Type(
                    "first argument to `matches` must have type `paths`".to_string(),
                ));
            }
            if type_check_expr(g, env)? != ExprType::Text {
                return Err(ExprError::Type(
                    "second argument to `matches` must have type `text`".to_string(),
                ));
            }
            if let Expr::Lit(Literal::Str(pattern)) = g {
                validate_glob_literal_sep(pattern)
                    .map_err(|e| ExprError::Type(format!("invalid glob `{pattern}`: {e}")))?;
            }
            Ok(ExprType::Bool)
        }
        "present" => {
            if args.len() != 1 {
                return Err(ExprError::Type(
                    "`present(ref?)` expects 1 argument".to_string(),
                ));
            }
            let Some(arg) = args.first() else {
                return Err(ExprError::Type("missing argument to `present`".to_string()));
            };
            let _ty = type_check_expr(arg, env)?;
            Ok(ExprType::Bool)
        }
        "coalesce" => {
            if args.is_empty() {
                return Err(ExprError::Type(
                    "`coalesce(...)` requires at least one argument".to_string(),
                ));
            }
            let mut guaranteed = false;
            for arg in args {
                let ty = type_check_expr(arg, env)?;
                if ty.unwrap_optional() != &ExprType::Text {
                    return Err(ExprError::Type(
                        "`coalesce` arguments must have type `text` or optional `text`".to_string(),
                    ));
                }
                if !ty.is_optional() {
                    guaranteed = true;
                }
            }
            if !guaranteed {
                return Err(ExprError::Type(
                    "`coalesce` requires at least one guaranteed non-optional `text` fallback"
                        .to_string(),
                ));
            }
            Ok(ExprType::Text)
        }
        "count" => {
            if args.len() != 1 {
                return Err(ExprError::Type("`count(x)` expects 1 argument".to_string()));
            }
            let Some(arg) = args.first() else {
                return Err(ExprError::Type("missing argument to `count`".to_string()));
            };
            let ty = type_check_expr(arg, env)?;
            match ty {
                ExprType::Paths
                | ExprType::ListText
                | ExprType::Document(
                    crate::document::DocumentKind::Tasks | crate::document::DocumentKind::Findings,
                ) => Ok(ExprType::Int),
                _ => Err(ExprError::Type(
                    "`count(x)` accepts only `tasks`, `findings`, `paths`, or `list<text>`"
                        .to_string(),
                )),
            }
        }
        "open" => {
            if args.len() != 1 {
                return Err(ExprError::Type(
                    "`open(severity)` expects 1 argument".to_string(),
                ));
            }
            let Some(arg) = args.first() else {
                return Err(ExprError::Type("missing argument to `open`".to_string()));
            };
            if type_check_expr(arg, env)? != ExprType::Text {
                return Err(ExprError::Type(
                    "`open(severity)` expects a severity string".to_string(),
                ));
            }
            if let Expr::Lit(Literal::Str(sev)) = arg {
                if FindingSeverity::parse(sev).is_none() {
                    return Err(ExprError::Type(format!(
                        "unknown finding severity `{sev}` (expected blocking, major, minor, or note)"
                    )));
                }
            }
            Ok(ExprType::Int)
        }
        "slug" => {
            if !(1..=2).contains(&args.len()) {
                return Err(ExprError::Type(
                    "`slug(s[, n])` expects 1 or 2 arguments".to_string(),
                ));
            }
            let Some(a) = args.first() else {
                return Err(ExprError::Type("missing arguments".to_string()));
            };
            if type_check_expr(a, env)? != ExprType::Text {
                return Err(ExprError::Type(
                    "`slug` expects `(text[, int])`".to_string(),
                ));
            }
            if let Some(b) = args.get(1) {
                if type_check_expr(b, env)? != ExprType::Int {
                    return Err(ExprError::Type(
                        "`slug` expects `(text[, int])`".to_string(),
                    ));
                }
            }
            Ok(ExprType::Text)
        }
        "truncate" => {
            if args.len() != 2 {
                return Err(ExprError::Type(format!(
                    "`{name}(s, n)` expects 2 arguments"
                )));
            }
            let (Some(a), Some(b)) = (args.first(), args.get(1)) else {
                return Err(ExprError::Type("missing arguments".to_string()));
            };
            if type_check_expr(a, env)? != ExprType::Text
                || type_check_expr(b, env)? != ExprType::Int
            {
                return Err(ExprError::Type(format!("`{name}` expects `(text, int)`")));
            }
            Ok(ExprType::Text)
        }
        "lower" | "upper" | "trim" => {
            if args.len() != 1 {
                return Err(ExprError::Type(format!("`{name}(s)` expects 1 argument")));
            }
            let Some(a) = args.first() else {
                return Err(ExprError::Type("missing argument".to_string()));
            };
            if type_check_expr(a, env)? != ExprType::Text {
                return Err(ExprError::Type(format!("`{name}` expects `text`")));
            }
            Ok(ExprType::Text)
        }
        "replace" => {
            if args.len() != 3 {
                return Err(ExprError::Type(
                    "`replace(s, a, b)` expects 3 arguments".to_string(),
                ));
            }
            for arg in args {
                if type_check_expr(arg, env)? != ExprType::Text {
                    return Err(ExprError::Type(
                        "`replace` expects `(text, text, text)`".to_string(),
                    ));
                }
            }
            Ok(ExprType::Text)
        }
        "regex_extract" => {
            if args.len() != 3 {
                return Err(ExprError::Type(
                    "`regex_extract(s, re, grp)` expects 3 arguments".to_string(),
                ));
            }
            let (Some(s), Some(re_arg), Some(grp)) = (args.first(), args.get(1), args.get(2))
            else {
                return Err(ExprError::Type("missing arguments".to_string()));
            };
            if type_check_expr(s, env)? != ExprType::Text
                || type_check_expr(re_arg, env)? != ExprType::Text
                || type_check_expr(grp, env)? != ExprType::Int
            {
                return Err(ExprError::Type(
                    "`regex_extract` expects `(text, text, int)`".to_string(),
                ));
            }
            if let Expr::Lit(Literal::Str(pattern)) = re_arg {
                validate_regex_pattern(pattern)
                    .map_err(|e| ExprError::Type(format!("invalid regex `{pattern}`: {e}")))?;
            }
            Ok(ExprType::Text)
        }
        "contains" => {
            if args.len() != 2 {
                return Err(ExprError::Type(
                    "`contains(list, item)` expects 2 arguments".to_string(),
                ));
            }
            let (Some(list), Some(item)) = (args.first(), args.get(1)) else {
                return Err(ExprError::Type("missing arguments".to_string()));
            };
            let list_ty = type_check_expr(list, env)?;
            if !matches!(list_ty, ExprType::ListText | ExprType::Paths) {
                return Err(ExprError::Type(
                    "first argument to `contains` must be `list<text>` or `paths`".to_string(),
                ));
            }
            if type_check_expr(item, env)? != ExprType::Text {
                return Err(ExprError::Type(
                    "second argument to `contains` must be `text`".to_string(),
                ));
            }
            Ok(ExprType::Bool)
        }
        other => Err(ExprError::Type(format!("unknown function `{other}`"))),
    }
}

/// Evaluates `expr` against `env`. Returns `Ok(None)` when a required reference is not yet known.
pub fn eval_expr(expr: &Expr, env: &dyn ValueEnv) -> Result<Option<ExprValue>, ExprError> {
    match expr {
        Expr::Lit(Literal::Bool(b)) => Ok(Some(ExprValue::Bool(*b))),
        Expr::Lit(Literal::Int(i)) => Ok(Some(ExprValue::Int(*i))),
        Expr::Lit(Literal::Str(s)) => Ok(Some(ExprValue::Text(s.clone()))),
        Expr::Ref(path) => Ok(env.get_ref(path)),
        Expr::Not(inner) => match eval_operand(inner, env)? {
            None => Ok(None),
            Some(ExprValue::Bool(b)) => Ok(Some(ExprValue::Bool(!b))),
            Some(_) => Err(ExprError::Eval("`!` requires a boolean".to_string())),
        },
        Expr::And(a, b) => match eval_operand(a, env)? {
            Some(ExprValue::Bool(false)) => Ok(Some(ExprValue::Bool(false))),
            Some(ExprValue::Bool(true)) => eval_operand(b, env),
            None => match eval_operand(b, env)? {
                Some(ExprValue::Bool(false)) => Ok(Some(ExprValue::Bool(false))),
                _ => Ok(None),
            },
            Some(_) => Err(ExprError::Eval("`&&` requires booleans".to_string())),
        },
        Expr::Or(a, b) => match eval_operand(a, env)? {
            Some(ExprValue::Bool(true)) => Ok(Some(ExprValue::Bool(true))),
            Some(ExprValue::Bool(false)) => eval_operand(b, env),
            None => match eval_operand(b, env)? {
                Some(ExprValue::Bool(true)) => Ok(Some(ExprValue::Bool(true))),
                _ => Ok(None),
            },
            Some(_) => Err(ExprError::Eval("`||` requires booleans".to_string())),
        },
        Expr::Cmp { op, left, right } => {
            let (Some(l), Some(r)) = (eval_operand(left, env)?, eval_operand(right, env)?) else {
                return Ok(None);
            };
            let res = match (op, l, r) {
                (CmpOp::Eq, ExprValue::Text(a), ExprValue::Text(b)) => a == b,
                (CmpOp::Ne, ExprValue::Text(a), ExprValue::Text(b)) => a != b,
                (CmpOp::Eq, ExprValue::Bool(a), ExprValue::Bool(b)) => a == b,
                (CmpOp::Ne, ExprValue::Bool(a), ExprValue::Bool(b)) => a != b,
                (CmpOp::Eq, ExprValue::Int(a), ExprValue::Int(b)) => a == b,
                (CmpOp::Ne, ExprValue::Int(a), ExprValue::Int(b)) => a != b,
                (CmpOp::Lt, ExprValue::Int(a), ExprValue::Int(b)) => a < b,
                (CmpOp::Le, ExprValue::Int(a), ExprValue::Int(b)) => a <= b,
                (CmpOp::Gt, ExprValue::Int(a), ExprValue::Int(b)) => a > b,
                (CmpOp::Ge, ExprValue::Int(a), ExprValue::Int(b)) => a >= b,
                _ => {
                    return Err(ExprError::Eval(
                        "incompatible runtime operand types in comparison".to_string(),
                    ));
                }
            };
            Ok(Some(ExprValue::Bool(res)))
        }
        Expr::InList { left, items } => {
            let Some(val) = eval_operand(left, env)? else {
                return Ok(None);
            };
            if !matches!(
                val,
                ExprValue::Text(_) | ExprValue::Int(_) | ExprValue::Bool(_)
            ) {
                return Err(ExprError::Eval(
                    "membership requires a present scalar".to_string(),
                ));
            }
            let found = items.iter().any(|item| match (&val, item) {
                (ExprValue::Text(s), Literal::Str(t)) => s == t,
                (ExprValue::Int(a), Literal::Int(b)) => a == b,
                (ExprValue::Bool(a), Literal::Bool(b)) => a == b,
                _ => false,
            });
            Ok(Some(ExprValue::Bool(found)))
        }
        Expr::Call { name, args } => eval_call(name, args, env),
    }
}

/// Only `present` and `coalesce` explicitly consume absent values. Propagate
/// other absences separately from invalid runtime arguments such as bad globs.
fn eval_operand(expr: &Expr, env: &dyn ValueEnv) -> Result<Option<ExprValue>, ExprError> {
    match eval_expr(expr, env)? {
        Some(ExprValue::Absent) => Err(ExprError::AbsentOperand),
        value => Ok(value),
    }
}

fn eval_call(
    name: &str,
    args: &[Expr],
    env: &dyn ValueEnv,
) -> Result<Option<ExprValue>, ExprError> {
    match name {
        "present" => {
            let Some(arg) = args.first() else {
                return Err(ExprError::Eval("`present` expects 1 argument".to_string()));
            };
            match eval_expr(arg, env)? {
                None => Ok(None),
                Some(ExprValue::Absent) => Ok(Some(ExprValue::Bool(false))),
                Some(_) => Ok(Some(ExprValue::Bool(true))),
            }
        }
        "coalesce" => {
            for arg in args {
                match eval_expr(arg, env)? {
                    None => return Ok(None),
                    Some(ExprValue::Text(s)) if !s.is_empty() => {
                        return Ok(Some(ExprValue::Text(s)));
                    }
                    Some(ExprValue::Absent) | Some(ExprValue::Text(_)) => {}
                    Some(_) => {
                        return Err(ExprError::Eval(
                            "`coalesce` expects text arguments".to_string(),
                        ));
                    }
                }
            }
            Ok(Some(ExprValue::Text(String::new())))
        }
        "count" => {
            let Some(arg) = args.first() else {
                return Err(ExprError::Eval("`count` expects 1 argument".to_string()));
            };
            match eval_operand(arg, env)? {
                None => Ok(None),
                Some(ExprValue::DocumentCount(n)) => Ok(Some(ExprValue::Int(n))),
                Some(ExprValue::Paths(v) | ExprValue::ListText(v)) => Ok(Some(ExprValue::Int(
                    i64::try_from(v.len()).unwrap_or(i64::MAX),
                ))),
                Some(_) => Err(ExprError::Eval(
                    "`count` received non-countable value".to_string(),
                )),
            }
        }
        "open" => {
            let Some(arg) = args.first() else {
                return Err(ExprError::Eval("`open` expects 1 argument".to_string()));
            };
            let Some(ExprValue::Text(sev_s)) = eval_operand(arg, env)? else {
                return Ok(None);
            };
            let sev = FindingSeverity::parse(&sev_s)
                .ok_or_else(|| ExprError::Eval(format!("unknown severity `{sev_s}`")))?;
            Ok(env.open_findings(sev).map(ExprValue::Int))
        }
        "matches" => {
            let (Some(a), Some(b)) = (args.first(), args.get(1)) else {
                return Err(ExprError::Eval("`matches` expects 2 arguments".to_string()));
            };
            let (Some(va), Some(vb)) = (eval_operand(a, env)?, eval_operand(b, env)?) else {
                return Ok(None);
            };
            let (ExprValue::Paths(paths), ExprValue::Text(pat)) = (va, vb) else {
                return Err(ExprError::Eval(
                    "`matches` expects `(paths, text)`".to_string(),
                ));
            };
            let mut matched = false;
            validate_glob_literal_sep(&pat)
                .map_err(|e| ExprError::Eval(format!("invalid glob `{pat}`: {e}")))?;
            for path in &paths {
                if glob_matches_literal_sep(&pat, path)
                    .map_err(|e| ExprError::Eval(format!("invalid glob `{pat}`: {e}")))?
                {
                    matched = true;
                    break;
                }
            }
            Ok(Some(ExprValue::Bool(matched)))
        }
        "slug" => {
            /// Default maximum character length for single-argument `slug(s)` calls.
            const DEFAULT_SLUG_MAX_LEN: usize = 48;
            if !(1..=2).contains(&args.len()) {
                return Err(ExprError::Eval(
                    "`slug` expects 1 or 2 arguments".to_string(),
                ));
            }
            let Some(a) = args.first() else {
                return Err(ExprError::Eval(
                    "`slug` expects 1 or 2 arguments".to_string(),
                ));
            };
            let Some(va) = eval_operand(a, env)? else {
                return Ok(None);
            };
            let ExprValue::Text(s) = va else {
                return Err(ExprError::Eval(
                    "`slug` expects `(text[, int])`".to_string(),
                ));
            };
            let max_len = if let Some(b) = args.get(1) {
                let Some(vb) = eval_operand(b, env)? else {
                    return Ok(None);
                };
                let ExprValue::Int(n) = vb else {
                    return Err(ExprError::Eval(
                        "`slug` expects `(text[, int])`".to_string(),
                    ));
                };
                usize::try_from(n).unwrap_or(0)
            } else {
                DEFAULT_SLUG_MAX_LEN
            };
            Ok(Some(ExprValue::Text(slugify(&s, max_len))))
        }
        "lower" | "upper" | "trim" => {
            let Some(a) = args.first() else {
                return Err(ExprError::Eval("expected 1 argument".to_string()));
            };
            let Some(ExprValue::Text(s)) = eval_operand(a, env)? else {
                return Ok(None);
            };
            let res = match name {
                "lower" => s.to_lowercase(),
                "upper" => s.to_uppercase(),
                _ => s.trim().to_string(),
            };
            Ok(Some(ExprValue::Text(res)))
        }
        "truncate" => {
            let (Some(a), Some(b)) = (args.first(), args.get(1)) else {
                return Err(ExprError::Eval(
                    "`truncate` expects 2 arguments".to_string(),
                ));
            };
            let (Some(ExprValue::Text(s)), Some(ExprValue::Int(n))) =
                (eval_operand(a, env)?, eval_operand(b, env)?)
            else {
                return Ok(None);
            };
            let limit = usize::try_from(n).unwrap_or(0);
            let res: String = s.chars().take(limit).collect();
            Ok(Some(ExprValue::Text(res)))
        }
        "replace" => {
            let (Some(a), Some(b), Some(c)) = (args.first(), args.get(1), args.get(2)) else {
                return Err(ExprError::Eval("`replace` expects 3 arguments".to_string()));
            };
            let (Some(ExprValue::Text(s)), Some(ExprValue::Text(from)), Some(ExprValue::Text(to))) = (
                eval_operand(a, env)?,
                eval_operand(b, env)?,
                eval_operand(c, env)?,
            ) else {
                return Ok(None);
            };
            Ok(Some(ExprValue::Text(s.replace(&from, &to))))
        }
        "regex_extract" => {
            let (Some(a), Some(b), Some(c)) = (args.first(), args.get(1), args.get(2)) else {
                return Err(ExprError::Eval(
                    "`regex_extract` expects 3 arguments".to_string(),
                ));
            };
            let (Some(ExprValue::Text(s)), Some(ExprValue::Text(pat)), Some(ExprValue::Int(grp))) = (
                eval_operand(a, env)?,
                eval_operand(b, env)?,
                eval_operand(c, env)?,
            ) else {
                return Ok(None);
            };
            let grp_idx = usize::try_from(grp).unwrap_or(0);
            let extracted = regex_extract_group(&s, &pat, grp_idx)
                .map_err(|e| ExprError::Eval(format!("invalid regex `{pat}`: {e}")))?;
            Ok(Some(ExprValue::Text(extracted)))
        }
        "contains" => {
            let (Some(a), Some(b)) = (args.first(), args.get(1)) else {
                return Err(ExprError::Eval(
                    "`contains` expects 2 arguments".to_string(),
                ));
            };
            let (Some(va), Some(vb)) = (eval_operand(a, env)?, eval_operand(b, env)?) else {
                return Ok(None);
            };
            let (ExprValue::ListText(list) | ExprValue::Paths(list), ExprValue::Text(item)) =
                (va, vb)
            else {
                return Err(ExprError::Eval(
                    "`contains` expects `(list<text>, text)`".to_string(),
                ));
            };
            Ok(Some(ExprValue::Bool(list.iter().any(|x| x == &item))))
        }
        other => Err(ExprError::Eval(format!("unknown function `{other}`"))),
    }
}

/// Evaluates a gate option's `fits` expression into three-valued [`FitsOutcome`].
pub fn eval_fits(expr: &Expr, env: &dyn ValueEnv) -> Result<FitsOutcome, ExprError> {
    match eval_expr(expr, env)? {
        None => Ok(FitsOutcome::NotYetKnown),
        Some(ExprValue::Bool(true)) => Ok(FitsOutcome::True),
        Some(ExprValue::Bool(false)) => Ok(FitsOutcome::False),
        Some(_) => Err(ExprError::Eval(
            "`fits` expression must evaluate to `bool`".to_string(),
        )),
    }
}

/// Validates a glob expression under `literal_separator(true)` semantics.
pub(crate) fn validate_glob_literal_sep(pattern: &str) -> Result<(), String> {
    #[cfg(feature = "full")]
    {
        GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(not(feature = "full"), feature = "wasm-slim"))]
    {
        compile_wasm_glob_regex(pattern).map(|_| ())
    }
}

/// A glob whose `*` never crosses `/`. Reading it costs far more than a match, so whoever asks
/// about many paths reads it once.
#[derive(Debug, Clone)]
pub(crate) struct LiteralSepGlob {
    #[cfg(feature = "full")]
    matcher: globset::GlobMatcher,
    #[cfg(all(not(feature = "full"), feature = "wasm-slim"))]
    matcher: regex_lite::Regex,
}

impl LiteralSepGlob {
    pub(crate) fn parse(pattern: &str) -> Result<Self, String> {
        #[cfg(feature = "full")]
        {
            let glob = GlobBuilder::new(pattern).literal_separator(true).build();
            let matcher = glob.map_err(|e| e.to_string())?.compile_matcher();
            Ok(Self { matcher })
        }
        #[cfg(all(not(feature = "full"), feature = "wasm-slim"))]
        {
            let matcher = compile_wasm_glob_regex(pattern)?;
            Ok(Self { matcher })
        }
    }

    pub(crate) fn matches(&self, path: &str) -> bool {
        self.matcher.is_match(path)
    }
}

/// Evaluates a single glob expression against `path` without allowing `*` to cross `/`.
pub(crate) fn glob_matches_literal_sep(pattern: &str, path: &str) -> Result<bool, String> {
    Ok(LiteralSepGlob::parse(pattern)?.matches(path))
}

/// Compiles a glob pattern onto `regex_lite::Regex` with `globset` `literal_separator(true)`
/// semantics (`*`/`?` never cross `/`, `**/` matches zero or more directories, `{a,b}` balanced
/// alternation, `[!...]`/`[^...]` and `[a-z]` character classes strictly excluding `/`, and `\`
/// escapes).
#[cfg(all(not(feature = "full"), feature = "wasm-slim"))]
fn compile_wasm_glob_regex(pattern: &str) -> Result<regex_lite::Regex, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len().saturating_mul(2) + 4);
    out.push('^');
    let mut i = 0;
    let mut brace_depth: usize = 0;
    while let Some(&ch) = chars.get(i) {
        match ch {
            '\\' => {
                i += 1;
                let Some(&escaped) = chars.get(i) else {
                    return Err("unclosed escape sequence in glob".to_string());
                };
                push_regex_escaped(&mut out, escaped);
                i += 1;
            }
            '*' => {
                if chars.get(i + 1) == Some(&'*') {
                    while chars.get(i) == Some(&'*') {
                        i += 1;
                    }
                    if chars.get(i) == Some(&'/') {
                        out.push_str("(?:[^/]+/)*");
                        i += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '{' => {
                brace_depth += 1;
                out.push_str("(?:");
                i += 1;
            }
            ',' if brace_depth > 0 => {
                out.push('|');
                i += 1;
            }
            '}' => {
                if brace_depth == 0 {
                    return Err("unmatched closing `}` in glob".to_string());
                }
                brace_depth -= 1;
                out.push(')');
                i += 1;
            }
            '[' => {
                i += 1;
                let negated = matches!(chars.get(i), Some('!' | '^'));
                if negated {
                    i += 1;
                }
                let mut items: Vec<(char, char)> = Vec::new();
                let mut closed = false;
                let mut first = true;
                while let Some(&cur) = chars.get(i) {
                    if cur == ']' && !first {
                        closed = true;
                        i += 1;
                        break;
                    }
                    first = false;
                    let start = if cur == '\\' {
                        i += 1;
                        let Some(&c) = chars.get(i) else {
                            return Err("unclosed character class escape in glob".to_string());
                        };
                        i += 1;
                        c
                    } else {
                        i += 1;
                        cur
                    };
                    if chars.get(i) == Some(&'-') && chars.get(i + 1).is_some_and(|&c| c != ']') {
                        i += 1;
                        let Some(&end_raw) = chars.get(i) else {
                            return Err("unclosed character range in glob".to_string());
                        };
                        let end = if end_raw == '\\' {
                            i += 1;
                            let Some(&c) = chars.get(i) else {
                                return Err("unclosed character class escape in glob".to_string());
                            };
                            i += 1;
                            c
                        } else {
                            i += 1;
                            end_raw
                        };
                        if end < start {
                            return Err("invalid character range in glob".to_string());
                        }
                        items.push((start, end));
                    } else {
                        items.push((start, start));
                    }
                }
                if !closed {
                    return Err("unclosed character class `[` in glob".to_string());
                }
                if negated {
                    out.push_str("[^/");
                    for (start, end) in items {
                        push_char_class_range(&mut out, start, end);
                    }
                    out.push(']');
                } else {
                    let mut filtered: Vec<(char, char)> = Vec::new();
                    for (start, end) in items {
                        if start == '/' && end == '/' {
                            continue;
                        }
                        if start <= '/' && '/' <= end {
                            if start < '/' {
                                filtered.push((start, '.'));
                            }
                            if '/' < end {
                                filtered.push(('0', end));
                            }
                        } else {
                            filtered.push((start, end));
                        }
                    }
                    if filtered.is_empty() {
                        out.push_str("[^\\s\\S]");
                    } else {
                        out.push('[');
                        for (start, end) in filtered {
                            push_char_class_range(&mut out, start, end);
                        }
                        out.push(']');
                    }
                }
            }
            other => {
                push_regex_escaped(&mut out, other);
                i += 1;
            }
        }
    }
    if brace_depth != 0 {
        return Err("unclosed `{` alternation in glob".to_string());
    }
    out.push('$');
    regex_lite::Regex::new(&out).map_err(|e| e.to_string())
}

#[cfg(all(not(feature = "full"), feature = "wasm-slim"))]
fn push_regex_escaped(out: &mut String, ch: char) {
    if matches!(
        ch,
        '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
    ) {
        out.push('\\');
    }
    out.push(ch);
}

#[cfg(all(not(feature = "full"), feature = "wasm-slim"))]
fn push_char_class_range(out: &mut String, start: char, end: char) {
    let push_cc = |buf: &mut String, c: char| {
        if matches!(c, '\\' | '-' | '[' | ']' | '^') {
            buf.push('\\');
        }
        buf.push(c);
    };
    push_cc(out, start);
    if end != start {
        out.push('-');
        push_cc(out, end);
    }
}

/// Validates a regex pattern for `regex_extract`.
fn validate_regex_pattern(pattern: &str) -> Result<(), String> {
    #[cfg(feature = "full")]
    {
        Regex::new(pattern).map(|_| ()).map_err(|e| e.to_string())
    }
    #[cfg(all(not(feature = "full"), feature = "wasm-slim"))]
    {
        regex_lite::Regex::new(pattern)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Evaluates `regex_extract` returning the requested capture group (or empty string).
fn regex_extract_group(input: &str, pattern: &str, group_idx: usize) -> Result<String, String> {
    #[cfg(feature = "full")]
    {
        let re = Regex::new(pattern).map_err(|e| e.to_string())?;
        Ok(re
            .captures(input)
            .and_then(|caps| caps.get(group_idx))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default())
    }
    #[cfg(all(not(feature = "full"), feature = "wasm-slim"))]
    {
        let re = regex_lite::Regex::new(pattern).map_err(|e| e.to_string())?;
        Ok(re
            .captures(input)
            .and_then(|caps| caps.get(group_idx))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default())
    }
}

/// Converts arbitrary text into lowercase ASCII kebab-case safe for git refs and paths.
pub fn slugify(input: &str, max_len: usize) -> String {
    #[cfg(feature = "full")]
    let mut out = slug::slugify(input);
    #[cfg(all(not(feature = "full"), feature = "wasm-slim"))]
    let mut out = {
        let mut s = String::with_capacity(input.len());
        let mut prev_dash = true;
        for ch in input.chars() {
            let folded: &str = match ch {
                'a'..='z' | '0'..='9' => {
                    s.push(ch);
                    prev_dash = false;
                    continue;
                }
                'A'..='Z' => {
                    s.push(ch.to_ascii_lowercase());
                    prev_dash = false;
                    continue;
                }
                'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' | 'Á' | 'À' | 'Â' | 'Ä' | 'Ã' | 'Å'
                | 'Ā' => "a",
                'æ' | 'Æ' => "ae",
                'ç' | 'ć' | 'č' | 'Ç' | 'Ć' | 'Č' => "c",
                'ď' | 'đ' | 'Ď' | 'Đ' => "d",
                'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ě' | 'É' | 'È' | 'Ê' | 'Ë' | 'Ē' | 'Ě' => {
                    "e"
                }
                'í' | 'ì' | 'î' | 'ï' | 'ī' | 'Í' | 'Ì' | 'Î' | 'Ï' | 'Ī' => "i",
                'ł' | 'Ł' => "l",
                'ñ' | 'ń' | 'ň' | 'Ñ' | 'Ń' | 'Ň' => "n",
                'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ō' | 'Ó' | 'Ò' | 'Ô' | 'Ö' | 'Õ' | 'Ø'
                | 'Ō' => "o",
                'œ' | 'Œ' => "oe",
                'ř' | 'Ř' => "r",
                'ś' | 'š' | 'Ś' | 'Š' => "s",
                'ß' => "ss",
                'ť' | 'Ť' => "t",
                'ú' | 'ù' | 'û' | 'ü' | 'ū' | 'ů' | 'Ú' | 'Ù' | 'Û' | 'Ü' | 'Ū' | 'Ů' => {
                    "u"
                }
                'ý' | 'ÿ' | 'Ý' | 'Ÿ' => "y",
                'ź' | 'ż' | 'ž' | 'Ź' | 'Ż' | 'Ž' => "z",
                _ => {
                    if !prev_dash {
                        s.push('-');
                        prev_dash = true;
                    }
                    continue;
                }
            };
            s.push_str(folded);
            prev_dash = false;
        }
        while s.ends_with('-') {
            s.pop();
        }
        s
    };
    if max_len > 0 && out.len() > max_len {
        out.truncate(max_len);
        while out.ends_with('-') {
            out.pop();
        }
    }
    out
}

/// Helper building an enum [`ExprType`] from a gate's declared options.
pub fn gate_enum_type(options: &[OptionId]) -> ExprType {
    ExprType::Enum(options.iter().map(|o| o.as_str().to_string()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestTypes;
    impl TypeEnv for TestTypes {
        fn resolve_ref(&self, path: &RefPath) -> Option<ExprType> {
            match (path.root.as_str(), path.segments.as_slice()) {
                ("gates", [g]) if g == "depth" => Some(ExprType::Enum(
                    ["quick", "direct", "thorough"]
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                )),
                ("nodes", [n, o]) if n == "sort" && o == "files" => Some(ExprType::Int),
                ("nodes", [n, o]) if n == "plan" && o == "tasks" => {
                    Some(ExprType::Document(crate::document::DocumentKind::Tasks))
                }
                ("task", [f]) if f == "files" => Some(ExprType::Paths),
                ("work_item", [f]) if f == "title" => {
                    Some(ExprType::Optional(Box::new(ExprType::Text)))
                }
                _ => None,
            }
        }
    }

    #[test]
    fn parses_type_checks_and_evaluates_fragua_expressions() {
        let e1 = parse_expr(r#"present(nodes.sort.files?) && nodes.sort.files <= 2"#).unwrap();
        assert_eq!(type_check_expr(&e1, &TestTypes).unwrap(), ExprType::Bool);

        let mut env = MapValueEnv::default();
        // Before `sort` produces `files`, `present(nodes.sort.files?)` is not yet known.
        assert_eq!(eval_fits(&e1, &env).unwrap(), FitsOutcome::NotYetKnown);
        // Once `sort` is explicitly known absent (out of walk), `present(...)` is false.
        env.values
            .insert("nodes.sort.files".to_string(), ExprValue::Absent);
        assert_eq!(eval_fits(&e1, &env).unwrap(), FitsOutcome::False);
        env.values
            .insert("nodes.sort.files".to_string(), ExprValue::Int(2));
        assert_eq!(eval_fits(&e1, &env).unwrap(), FitsOutcome::True);
        env.values
            .insert("nodes.sort.files".to_string(), ExprValue::Int(3));
        assert_eq!(eval_fits(&e1, &env).unwrap(), FitsOutcome::False);

        let e2 = parse_expr("count(nodes.plan.tasks) <= 3").unwrap();
        assert_eq!(type_check_expr(&e2, &TestTypes).unwrap(), ExprType::Bool);
        assert_eq!(eval_fits(&e2, &env).unwrap(), FitsOutcome::NotYetKnown);
        env.values
            .insert("nodes.plan.tasks".to_string(), ExprValue::DocumentCount(5));
        assert_eq!(eval_fits(&e2, &env).unwrap(), FitsOutcome::False);

        // Rejects invalid gate option statically.
        let bad = parse_expr(r#"gates.depth == "mega""#).unwrap();
        assert!(type_check_expr(&bad, &TestTypes).is_err());

        // Rejects direct comparison of optional without coalesce.
        let bad_opt = parse_expr(r#"work_item.title == "fix""#).unwrap();
        assert!(type_check_expr(&bad_opt, &TestTypes).is_err());

        let good_opt =
            parse_expr(r#"coalesce(work_item.title, "fallback") == "fallback""#).unwrap();
        assert_eq!(
            type_check_expr(&good_opt, &TestTypes).unwrap(),
            ExprType::Bool
        );
        assert_eq!(
            eval_expr(&good_opt, &env).unwrap(),
            Some(ExprValue::Bool(true))
        );

        // Matches and slug functions.
        let m = parse_expr(r#"matches(task.files, "**/*.sql")"#).unwrap();
        assert_eq!(type_check_expr(&m, &TestTypes).unwrap(), ExprType::Bool);
        env.values.insert(
            "task.files".to_string(),
            ExprValue::Paths(vec!["db/migrations/001.sql".to_string()]),
        );
        assert_eq!(eval_expr(&m, &env).unwrap(), Some(ExprValue::Bool(true)));

        assert_eq!(slugify("Fix Bug #42: Parse!", 10), "fix-bug-42");
        assert_eq!(slugify("Café & Über", 32), "cafe-uber");

        // Glob parity across `{a,b}`, zero-directory `/**/`, negation, literal `/` exclusion,
        // and escapes (`full` globset and `wasm-slim` regex-lite).
        assert!(glob_matches_literal_sep("src/*.{rs,toml}", "src/lib.rs").unwrap());
        assert!(!glob_matches_literal_sep("src/*.{rs,toml}", "src/a/lib.rs").unwrap());
        assert!(validate_glob_literal_sep("src/{unclosed").is_err());
        assert!(glob_matches_literal_sep("a/**/b", "a/b").unwrap());
        assert!(glob_matches_literal_sep("a/**/b", "a/x/y/b").unwrap());
        assert!(glob_matches_literal_sep("[^a]", "b").unwrap());
        assert!(!glob_matches_literal_sep("[^a]", "a").unwrap());
        assert!(!glob_matches_literal_sep("[^a]", "/").unwrap());
        assert!(glob_matches_literal_sep("[.-0]", ".").unwrap());
        assert!(glob_matches_literal_sep("[.-0]", "0").unwrap());
        assert!(!glob_matches_literal_sep("[.-0]", "/").unwrap());
        assert!(glob_matches_literal_sep(r"a\*b", "a*b").unwrap());
        assert!(!glob_matches_literal_sep(r"a\*b", "axb").unwrap());
    }

    #[test]
    fn extract_templates_handles_braces_inside_quoted_strings() {
        let tmpl = r#"branch-${replace(work_item.title, "}", "")}-${regex_extract(work_item.title, "^[a-z]{2,4}$", 0)}"#;
        let exprs = extract_templates(tmpl).unwrap();
        assert_eq!(exprs.len(), 2);
    }

    #[test]
    fn parser_rejects_excessive_nesting_depth() {
        let deep = format!(
            "{}true{}",
            "(".repeat(MAX_EXPR_DEPTH + 4),
            ")".repeat(MAX_EXPR_DEPTH + 4)
        );
        assert!(parse_expr(&deep).is_err());
        let deep_not = format!("{}true", "!".repeat(MAX_EXPR_DEPTH + 4));
        assert!(parse_expr(&deep_not).is_err());
    }
}
