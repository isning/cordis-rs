//! Zero-V8 lightweight embedded JS engine (`LightweightJsVm`) with enforced
//! byte-level memory limits and step/wall-time interrupt handling.
//!
//! Designed for tiny per-plugin memory footprint (~few KiB per instance) so
//! 280+ concurrent plugin instances run comfortably within `< 20 MB` RSS.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cordis_permissions::PermissionChecker;

use crate::{InterruptContext, InterruptHandler, QuickJsError, QuickJsResourceLimits};

/// Runtime value inside [`LightweightJsVm`].
#[derive(Debug, Clone)]
pub enum JsValue {
    /// JavaScript `undefined`.
    Undefined,
    /// JavaScript `null`.
    Null,
    /// JavaScript `boolean`.
    Bool(bool),
    /// JavaScript IEEE-754 `number`.
    Number(f64),
    /// JavaScript UTF-8 `string`.
    String(String),
    /// JavaScript `Array`.
    Array(Vec<JsValue>),
    /// JavaScript `Uint8Array` byte buffer.
    Bytes(Vec<u8>),
    /// JavaScript plain object `{ key: value }`.
    Object(HashMap<String, JsValue>),
    /// JavaScript function closure.
    Function(JsFunction),
}

/// Callable JS function (named declaration or arrow function).
#[derive(Debug, Clone)]
pub struct JsFunction {
    /// Optional function name.
    pub name: Option<String>,
    /// Parameter identifiers.
    pub params: Vec<String>,
    /// Function body statements.
    pub body: Vec<Stmt>,
    /// Captured lexical bindings from enclosing scopes.
    pub captured: HashMap<String, JsValue>,
}

impl JsFunction {
    /// Estimates heap/structural memory footprint in bytes including captured lexical bindings.
    pub fn approx_bytes(&self) -> usize {
        let params_bytes = self
            .params
            .iter()
            .fold(0usize, |acc, p| acc.saturating_add(p.len()));
        let captured_bytes = self.captured.iter().fold(0usize, |acc, (k, v)| {
            acc.saturating_add(
                32usize
                    .saturating_add(k.len())
                    .saturating_add(v.approx_bytes()),
            )
        });
        64usize
            .saturating_add(params_bytes)
            .saturating_add(captured_bytes)
    }
}

impl JsValue {
    /// Estimates heap/structural memory footprint in bytes for memory-limit accounting.
    pub fn approx_bytes(&self) -> usize {
        match self {
            Self::Undefined | Self::Null | Self::Bool(_) | Self::Number(_) => 16,
            Self::String(s) => 24usize.saturating_add(s.len()),
            Self::Bytes(b) => 24usize.saturating_add(b.len()),
            Self::Array(items) => 24usize.saturating_add(
                items
                    .iter()
                    .fold(0usize, |acc, item| acc.saturating_add(item.approx_bytes())),
            ),
            Self::Object(map) => 32usize.saturating_add(map.iter().fold(0usize, |acc, (k, v)| {
                acc.saturating_add(
                    32usize
                        .saturating_add(k.len())
                        .saturating_add(v.approx_bytes()),
                )
            })),
            Self::Function(f) => f.approx_bytes(),
        }
    }

    /// JavaScript truthiness coercion.
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(b) => *b,
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::String(s) => !s.is_empty(),
            Self::Array(_) | Self::Bytes(_) | Self::Object(_) | Self::Function(_) => true,
        }
    }

    /// Converts to JS string representation.
    pub fn to_js_string(&self) -> String {
        match self {
            Self::Undefined => "undefined".to_owned(),
            Self::Null => "null".to_owned(),
            Self::Bool(b) => b.to_string(),
            Self::Number(n) => {
                if n.fract() == 0.0 && n.abs() < (i64::MAX as f64) {
                    format!("{}", *n as i64)
                } else {
                    n.to_string()
                }
            }
            Self::String(s) => s.clone(),
            Self::Bytes(b) => format!("[Uint8Array({})]", b.len()),
            Self::Array(arr) => arr
                .iter()
                .map(Self::to_js_string)
                .collect::<Vec<_>>()
                .join(","),
            Self::Object(_) => "[object Object]".to_owned(),
            Self::Function(_) => "[Function]".to_owned(),
        }
    }

    /// Converts to `f64` number.
    pub fn to_number(&self) -> f64 {
        match self {
            Self::Undefined => f64::NAN,
            Self::Null => 0.0,
            Self::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            Self::Number(n) => *n,
            Self::String(s) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
            _ => f64::NAN,
        }
    }

    /// Converts a `serde_json::Value` into a [`JsValue`].
    pub fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => Self::Number(n.as_f64().unwrap_or(0.0)),
            serde_json::Value::String(s) => Self::String(s.clone()),
            serde_json::Value::Array(arr) => Self::Array(arr.iter().map(Self::from_json).collect()),
            serde_json::Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// Converts a [`JsValue`] into a `serde_json::Value`.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Undefined | Self::Null => serde_json::Value::Null,
            Self::Bool(b) => serde_json::Value::Bool(*b),
            Self::Number(n) => {
                if n.is_finite() && n.fract() == 0.0 && *n >= (i64::MIN as f64) && *n <= (i64::MAX as f64) {
                    serde_json::Value::Number((*n as i64).into())
                } else {
                    serde_json::Number::from_f64(*n)
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null)
                }
            }
            Self::String(s) => serde_json::Value::String(s.clone()),
            Self::Bytes(b) => serde_json::Value::Array(
                b.iter()
                    .map(|byte| serde_json::Value::Number((*byte).into()))
                    .collect(),
            ),
            Self::Array(arr) => serde_json::Value::Array(arr.iter().map(Self::to_json).collect()),
            Self::Object(map) => {
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    out.insert(k.clone(), v.to_json());
                }
                serde_json::Value::Object(out)
            }
            Self::Function(_) => serde_json::Value::Null,
        }
    }

    fn strict_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) | (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            _ => false,
        }
    }
}

/// Host service callback bridge invoked when JS calls `ctx.call(service, payload)`.
pub type HostServiceCallFn =
    dyn Fn(&str, serde_json::Value) -> Result<serde_json::Value, String> + Send + Sync;

/// Host event sink callback invoked when JS calls `ctx.emit(event, payload)`.
pub type HostEventSinkFn = dyn Fn(&str, serde_json::Value) + Send + Sync;

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Number(f64),
    Str(String),
    // Keywords
    Let,
    Const,
    Var,
    Function,
    Return,
    If,
    Else,
    While,
    For,
    Break,
    Continue,
    True,
    False,
    Null,
    Undefined,
    New,
    Export,
    Default,
    Throw,
    Typeof,
    // Punctuation & operators
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Semi,
    Colon,
    Dot,
    Question,
    Arrow,
    Eq,
    EqEq,
    EqEqEq,
    NotEq,
    NotEqEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Plus,
    PlusPlus,
    PlusEq,
    Minus,
    MinusMinus,
    MinusEq,
    Star,
    StarEq,
    Slash,
    Percent,
    Bang,
    AndAnd,
    OrOr,
    Eof,
}

fn tokenize(source: &str) -> Result<Vec<Token>, QuickJsError> {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut tokens = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `// ...`
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 >= bytes.len() {
                return Err(QuickJsError::Parse("unterminated block comment".to_owned()));
            }
            i += 2;
            continue;
        }
        // String literal
        if b == b'"' || b == b'\'' || b == b'`' {
            let quote = b;
            i += 1;
            let mut s = String::new();
            while i < bytes.len() && bytes[i] != quote {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    match bytes[i] {
                        b'n' => s.push('\n'),
                        b'r' => s.push('\r'),
                        b't' => s.push('\t'),
                        b'\\' => s.push('\\'),
                        b'"' => s.push('"'),
                        b'\'' => s.push('\''),
                        b'`' => s.push('`'),
                        other => s.push(other as char),
                    }
                    i += 1;
                } else {
                    let ch = source[i..]
                        .chars()
                        .next()
                        .ok_or_else(|| QuickJsError::Parse("invalid utf-8 in string".to_owned()))?;
                    s.push(ch);
                    i += ch.len_utf8();
                }
            }
            if i >= bytes.len() {
                return Err(QuickJsError::Parse("unterminated string literal".to_owned()));
            }
            i += 1;
            tokens.push(Token::Str(s));
            continue;
        }
        // Number literal
        if b.is_ascii_digit() {
            let start = i;
            let mut has_dot = false;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || bytes[i] == b'_'
                    || (bytes[i] == b'.' && !has_dot))
            {
                if bytes[i] == b'.' {
                    has_dot = true;
                }
                i += 1;
            }
            let num_str: String = source[start..i].chars().filter(|&c| c != '_').collect();
            let val = num_str
                .parse::<f64>()
                .map_err(|e| QuickJsError::Parse(format!("invalid number `{num_str}`: {e}")))?;
            tokens.push(Token::Number(val));
            continue;
        }
        // Identifier / keyword
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            let ident = &source[start..i];
            let tok = match ident {
                "let" => Token::Let,
                "const" => Token::Const,
                "var" => Token::Var,
                "function" => Token::Function,
                "return" => Token::Return,
                "if" => Token::If,
                "else" => Token::Else,
                "while" => Token::While,
                "for" => Token::For,
                "break" => Token::Break,
                "continue" => Token::Continue,
                "true" => Token::True,
                "false" => Token::False,
                "null" => Token::Null,
                "undefined" => Token::Undefined,
                "new" => Token::New,
                "export" => Token::Export,
                "default" => Token::Default,
                "throw" => Token::Throw,
                "typeof" => Token::Typeof,
                _ => Token::Ident(ident.to_owned()),
            };
            tokens.push(tok);
            continue;
        }

        // Multi-char operators
        let rem = &source[i..];
        if rem.starts_with("===") {
            tokens.push(Token::EqEqEq);
            i += 3;
        } else if rem.starts_with("!==") {
            tokens.push(Token::NotEqEq);
            i += 3;
        } else if rem.starts_with("==") {
            tokens.push(Token::EqEq);
            i += 2;
        } else if rem.starts_with("!=") {
            tokens.push(Token::NotEq);
            i += 2;
        } else if rem.starts_with("<=") {
            tokens.push(Token::LtEq);
            i += 2;
        } else if rem.starts_with(">=") {
            tokens.push(Token::GtEq);
            i += 2;
        } else if rem.starts_with("&&") {
            tokens.push(Token::AndAnd);
            i += 2;
        } else if rem.starts_with("||") {
            tokens.push(Token::OrOr);
            i += 2;
        } else if rem.starts_with("=>") {
            tokens.push(Token::Arrow);
            i += 2;
        } else if rem.starts_with("++") {
            tokens.push(Token::PlusPlus);
            i += 2;
        } else if rem.starts_with("--") {
            tokens.push(Token::MinusMinus);
            i += 2;
        } else if rem.starts_with("+=") {
            tokens.push(Token::PlusEq);
            i += 2;
        } else if rem.starts_with("-=") {
            tokens.push(Token::MinusEq);
            i += 2;
        } else if rem.starts_with("*=") {
            tokens.push(Token::StarEq);
            i += 2;
        } else {
            let tok = match b {
                b'(' => Token::LParen,
                b')' => Token::RParen,
                b'{' => Token::LBrace,
                b'}' => Token::RBrace,
                b'[' => Token::LBracket,
                b']' => Token::RBracket,
                b',' => Token::Comma,
                b';' => Token::Semi,
                b':' => Token::Colon,
                b'.' => Token::Dot,
                b'?' => Token::Question,
                b'=' => Token::Eq,
                b'<' => Token::Lt,
                b'>' => Token::Gt,
                b'+' => Token::Plus,
                b'-' => Token::Minus,
                b'*' => Token::Star,
                b'/' => Token::Slash,
                b'%' => Token::Percent,
                b'!' => Token::Bang,
                other => {
                    return Err(QuickJsError::Parse(format!(
                        "unexpected character `{}` at byte offset {i}",
                        other as char
                    )));
                }
            };
            tokens.push(tok);
            i += 1;
        }
    }

    tokens.push(Token::Eof);
    Ok(tokens)
}

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

/// Parsed JS statement.
#[derive(Debug, Clone)]
pub enum Stmt {
    /// Variable declaration (`let`/`const`/`var`).
    VarDecl {
        /// Binding name.
        name: String,
        /// Optional initializer expression.
        init: Option<Expr>,
    },
    /// Function declaration.
    FnDecl {
        /// Function name.
        name: String,
        /// Parameter names.
        params: Vec<String>,
        /// Body statements.
        body: Vec<Stmt>,
    },
    /// Block `{ ... }`.
    Block(Vec<Stmt>),
    /// `if (cond) then_branch else else_branch`.
    If {
        /// Condition expression.
        cond: Expr,
        /// Then branch.
        then_branch: Box<Stmt>,
        /// Optional else branch.
        else_branch: Option<Box<Stmt>>,
    },
    /// `while (cond) body`.
    While {
        /// Loop condition.
        cond: Expr,
        /// Loop body.
        body: Box<Stmt>,
    },
    /// `for (init; cond; update) body`.
    For {
        /// Optional initializer statement.
        init: Option<Box<Stmt>>,
        /// Optional condition expression.
        cond: Option<Expr>,
        /// Optional step expression.
        update: Option<Expr>,
        /// Loop body.
        body: Box<Stmt>,
    },
    /// `return expr?;`.
    Return(Option<Expr>),
    /// `break;`.
    Break,
    /// `continue;`.
    Continue,
    /// `throw expr;`.
    Throw(Expr),
    /// Expression statement.
    Expr(Expr),
}

/// Binary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Mod,
    /// `==` / `===`
    Eq,
    /// `!=` / `!==`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `&&`
    And,
    /// `||`
    Or,
}

/// Assignment operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    /// `=`
    Assign,
    /// `+=`
    AddAssign,
    /// `-=`
    SubAssign,
    /// `*=`
    MulAssign,
}

/// Unary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-x`
    Neg,
    /// `!x`
    Not,
    /// `typeof x`
    Typeof,
}

/// Parsed JS expression.
#[derive(Debug, Clone)]
pub enum Expr {
    /// `undefined`
    Undefined,
    /// `null`
    Null,
    /// Boolean literal
    Bool(bool),
    /// Numeric literal
    Number(f64),
    /// String literal
    Str(String),
    /// Identifier reference
    Ident(String),
    /// Array literal `[...]`
    Array(Vec<Expr>),
    /// Object literal `{ k: v, ... }`
    Object(Vec<(String, Expr)>),
    /// Arrow or anonymous function `(params) => body`
    Function {
        /// Parameter names
        params: Vec<String>,
        /// Function body
        body: Vec<Stmt>,
    },
    /// Unary operation
    Unary {
        /// Operator
        op: UnaryOp,
        /// Operand
        expr: Box<Expr>,
    },
    /// Binary operation
    Binary {
        /// Left operand
        left: Box<Expr>,
        /// Operator
        op: BinOp,
        /// Right operand
        right: Box<Expr>,
    },
    /// Ternary `cond ? then_expr : else_expr`
    Ternary {
        /// Condition
        cond: Box<Expr>,
        /// True branch
        then_expr: Box<Expr>,
        /// False branch
        else_expr: Box<Expr>,
    },
    /// Variable assignment `name = value`
    AssignIdent {
        /// Target variable
        name: String,
        /// Assignment operator
        op: AssignOp,
        /// RHS value
        value: Box<Expr>,
    },
    /// Member assignment `obj.prop = value`
    AssignMember {
        /// Object expression
        object: Box<Expr>,
        /// Property key
        property: String,
        /// RHS value
        value: Box<Expr>,
    },
    /// Index assignment `obj[idx] = value`
    AssignIndex {
        /// Target container
        object: Box<Expr>,
        /// Index expression
        index: Box<Expr>,
        /// RHS value
        value: Box<Expr>,
    },
    /// Member access `obj.prop`
    Member {
        /// Object expression
        object: Box<Expr>,
        /// Property name
        property: String,
    },
    /// Computed index access `obj[index]`
    Index {
        /// Object/Array expression
        object: Box<Expr>,
        /// Index expression
        index: Box<Expr>,
    },
    /// Function or method call `callee(args...)`
    Call {
        /// Callee expression
        callee: Box<Expr>,
        /// Argument expressions
        args: Vec<Expr>,
    },
    /// Constructor `new Ctor(args...)`
    New {
        /// Constructor name
        ctor: String,
        /// Argument expressions
        args: Vec<Expr>,
    },
}

// ---------------------------------------------------------------------------
// Recursive-Descent Parser
// ---------------------------------------------------------------------------

const MAX_PARSE_DEPTH: usize = 64;
const MAX_CALL_DEPTH: usize = 32;

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            pos: 0,
            depth: 0,
        }
    }

    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    fn peek_at(&self, offset: usize) -> &Token {
        self.tokens.get(self.pos + offset).unwrap_or(&Token::Eof)
    }

    fn advance(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, expected: &Token) -> bool {
        if self.peek() == expected {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &Token) -> Result<(), QuickJsError> {
        if self.eat(expected) {
            Ok(())
        } else {
            Err(QuickJsError::Parse(format!(
                "expected {:?}, found {:?}",
                expected,
                self.peek()
            )))
        }
    }

    fn expect_ident(&mut self) -> Result<String, QuickJsError> {
        match self.advance() {
            Token::Ident(name) => Ok(name),
            Token::Default => Ok("default".to_owned()),
            other => Err(QuickJsError::Parse(format!(
                "expected identifier, found {other:?}"
            ))),
        }
    }

    fn parse_program(&mut self) -> Result<Vec<Stmt>, QuickJsError> {
        let mut stmts = Vec::new();
        while !matches!(self.peek(), Token::Eof) {
            if self.eat(&Token::Semi) {
                continue;
            }
            stmts.push(self.parse_stmt()?);
        }
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, QuickJsError> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(QuickJsError::Parse(
                "maximum nesting depth exceeded".to_owned(),
            ));
        }
        self.depth += 1;
        let res = self.parse_stmt_inner();
        self.depth -= 1;
        res
    }

    fn parse_stmt_inner(&mut self) -> Result<Stmt, QuickJsError> {
        match self.peek() {
            Token::Export => {
                self.advance();
                if self.eat(&Token::Default) {
                    if matches!(self.peek(), Token::Function) {
                        self.advance();
                        let name = match self.peek() {
                            Token::Ident(_) => self.expect_ident()?,
                            _ => "default".to_owned(),
                        };
                        let params = self.parse_param_list()?;
                        let body = self.parse_block_stmts()?;
                        return Ok(Stmt::FnDecl { name, params, body });
                    }
                    let expr = self.parse_expr()?;
                    self.eat(&Token::Semi);
                    return Ok(Stmt::VarDecl {
                        name: "default".to_owned(),
                        init: Some(expr),
                    });
                }
                self.parse_stmt()
            }
            Token::Let | Token::Const | Token::Var => {
                self.advance();
                let name = self.expect_ident()?;
                let init = if self.eat(&Token::Eq) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.eat(&Token::Semi);
                Ok(Stmt::VarDecl { name, init })
            }
            Token::Function => {
                self.advance();
                let name = self.expect_ident()?;
                let params = self.parse_param_list()?;
                let body = self.parse_block_stmts()?;
                Ok(Stmt::FnDecl { name, params, body })
            }
            Token::LBrace => Ok(Stmt::Block(self.parse_block_stmts()?)),
            Token::If => {
                self.advance();
                self.expect(&Token::LParen)?;
                let cond = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                let then_branch = Box::new(self.parse_stmt()?);
                let else_branch = if self.eat(&Token::Else) {
                    Some(Box::new(self.parse_stmt()?))
                } else {
                    None
                };
                Ok(Stmt::If {
                    cond,
                    then_branch,
                    else_branch,
                })
            }
            Token::While => {
                self.advance();
                self.expect(&Token::LParen)?;
                let cond = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                let body = Box::new(self.parse_stmt()?);
                Ok(Stmt::While { cond, body })
            }
            Token::For => {
                self.advance();
                self.expect(&Token::LParen)?;
                let init = if self.eat(&Token::Semi) {
                    None
                } else if matches!(self.peek(), Token::Let | Token::Const | Token::Var) {
                    Some(Box::new(self.parse_stmt()?))
                } else {
                    let expr = self.parse_expr()?;
                    self.expect(&Token::Semi)?;
                    Some(Box::new(Stmt::Expr(expr)))
                };
                let cond = if self.eat(&Token::Semi) {
                    None
                } else {
                    let c = self.parse_expr()?;
                    self.expect(&Token::Semi)?;
                    Some(c)
                };
                let update = if self.eat(&Token::RParen) {
                    None
                } else {
                    let u = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    Some(u)
                };
                let body = Box::new(self.parse_stmt()?);
                Ok(Stmt::For {
                    init,
                    cond,
                    update,
                    body,
                })
            }
            Token::Return => {
                self.advance();
                if matches!(self.peek(), Token::Semi | Token::RBrace | Token::Eof) {
                    self.eat(&Token::Semi);
                    Ok(Stmt::Return(None))
                } else {
                    let expr = self.parse_expr()?;
                    self.eat(&Token::Semi);
                    Ok(Stmt::Return(Some(expr)))
                }
            }
            Token::Break => {
                self.advance();
                self.eat(&Token::Semi);
                Ok(Stmt::Break)
            }
            Token::Continue => {
                self.advance();
                self.eat(&Token::Semi);
                Ok(Stmt::Continue)
            }
            Token::Throw => {
                self.advance();
                let expr = self.parse_expr()?;
                self.eat(&Token::Semi);
                Ok(Stmt::Throw(expr))
            }
            _ => {
                let expr = self.parse_expr()?;
                self.eat(&Token::Semi);
                Ok(Stmt::Expr(expr))
            }
        }
    }

    fn parse_param_list(&mut self) -> Result<Vec<String>, QuickJsError> {
        self.expect(&Token::LParen)?;
        let mut params = Vec::new();
        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            params.push(self.expect_ident()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(params)
    }

    fn parse_block_stmts(&mut self) -> Result<Vec<Stmt>, QuickJsError> {
        self.expect(&Token::LBrace)?;
        let mut stmts = Vec::new();
        while !matches!(self.peek(), Token::RBrace | Token::Eof) {
            if self.eat(&Token::Semi) {
                continue;
            }
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&Token::RBrace)?;
        Ok(stmts)
    }

    fn parse_expr(&mut self) -> Result<Expr, QuickJsError> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(QuickJsError::Parse(
                "maximum nesting depth exceeded".to_owned(),
            ));
        }
        self.depth += 1;
        let res = self.parse_expr_inner();
        self.depth -= 1;
        res
    }

    fn parse_expr_inner(&mut self) -> Result<Expr, QuickJsError> {
        // Check for single-param arrow function: `x => ...`
        if let Token::Ident(param) = self.peek().clone()
            && matches!(self.peek_at(1), Token::Arrow)
        {
            self.advance();
            self.advance();
            let body = self.parse_arrow_body()?;
            return Ok(Expr::Function {
                params: vec![param],
                body,
            });
        }
        // Check for multi-param / zero-param arrow function: `(a, b) => ...`
        if matches!(self.peek(), Token::LParen) && self.looks_like_arrow_fn() {
            let params = self.parse_param_list()?;
            self.expect(&Token::Arrow)?;
            let body = self.parse_arrow_body()?;
            return Ok(Expr::Function { params, body });
        }

        self.parse_assignment()
    }

    fn looks_like_arrow_fn(&self) -> bool {
        let mut idx = 1usize;
        while idx < 32 {
            match self.peek_at(idx) {
                Token::RParen => return matches!(self.peek_at(idx + 1), Token::Arrow),
                Token::Ident(_) | Token::Comma => idx += 1,
                _ => return false,
            }
        }
        false
    }

    fn parse_arrow_body(&mut self) -> Result<Vec<Stmt>, QuickJsError> {
        if matches!(self.peek(), Token::LBrace) {
            self.parse_block_stmts()
        } else {
            let expr = self.parse_expr()?;
            Ok(vec![Stmt::Return(Some(expr))])
        }
    }

    fn parse_assignment(&mut self) -> Result<Expr, QuickJsError> {
        let left = self.parse_ternary()?;
        let op = match self.peek() {
            Token::Eq => Some(AssignOp::Assign),
            Token::PlusEq => Some(AssignOp::AddAssign),
            Token::MinusEq => Some(AssignOp::SubAssign),
            Token::StarEq => Some(AssignOp::MulAssign),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            let value = Box::new(self.parse_expr()?);
            return match left {
                Expr::Ident(name) => Ok(Expr::AssignIdent { name, op, value }),
                Expr::Member { object, property } if op == AssignOp::Assign => {
                    Ok(Expr::AssignMember {
                        object,
                        property,
                        value,
                    })
                }
                Expr::Index { object, index } if op == AssignOp::Assign => Ok(Expr::AssignIndex {
                    object,
                    index,
                    value,
                }),
                _ => Err(QuickJsError::Parse("invalid assignment target".to_owned())),
            };
        }
        Ok(left)
    }

    fn parse_ternary(&mut self) -> Result<Expr, QuickJsError> {
        let cond = self.parse_or()?;
        if self.eat(&Token::Question) {
            let then_expr = self.parse_expr()?;
            self.expect(&Token::Colon)?;
            let else_expr = self.parse_expr()?;
            return Ok(Expr::Ternary {
                cond: Box::new(cond),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
            });
        }
        Ok(cond)
    }

    fn parse_or(&mut self) -> Result<Expr, QuickJsError> {
        let saved_depth = self.depth;
        let result = (|| {
            let mut left = self.parse_and()?;
            while self.eat(&Token::OrOr) {
                self.depth += 1;
                if self.depth > MAX_PARSE_DEPTH {
                    return Err(QuickJsError::Parse(
                        "maximum nesting depth exceeded".to_owned(),
                    ));
                }
                let right = self.parse_and()?;
                left = Expr::Binary {
                    left: Box::new(left),
                    op: BinOp::Or,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_and(&mut self) -> Result<Expr, QuickJsError> {
        let saved_depth = self.depth;
        let result = (|| {
            let mut left = self.parse_equality()?;
            while self.eat(&Token::AndAnd) {
                self.depth += 1;
                if self.depth > MAX_PARSE_DEPTH {
                    return Err(QuickJsError::Parse(
                        "maximum nesting depth exceeded".to_owned(),
                    ));
                }
                let right = self.parse_equality()?;
                left = Expr::Binary {
                    left: Box::new(left),
                    op: BinOp::And,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_equality(&mut self) -> Result<Expr, QuickJsError> {
        let saved_depth = self.depth;
        let result = (|| {
            let mut left = self.parse_comparison()?;
            loop {
                let op = match self.peek() {
                    Token::EqEq | Token::EqEqEq => BinOp::Eq,
                    Token::NotEq | Token::NotEqEq => BinOp::NotEq,
                    _ => break,
                };
                self.depth += 1;
                if self.depth > MAX_PARSE_DEPTH {
                    return Err(QuickJsError::Parse(
                        "maximum nesting depth exceeded".to_owned(),
                    ));
                }
                self.advance();
                let right = self.parse_comparison()?;
                left = Expr::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_comparison(&mut self) -> Result<Expr, QuickJsError> {
        let saved_depth = self.depth;
        let result = (|| {
            let mut left = self.parse_additive()?;
            loop {
                let op = match self.peek() {
                    Token::Lt => BinOp::Lt,
                    Token::LtEq => BinOp::LtEq,
                    Token::Gt => BinOp::Gt,
                    Token::GtEq => BinOp::GtEq,
                    _ => break,
                };
                self.depth += 1;
                if self.depth > MAX_PARSE_DEPTH {
                    return Err(QuickJsError::Parse(
                        "maximum nesting depth exceeded".to_owned(),
                    ));
                }
                self.advance();
                let right = self.parse_additive()?;
                left = Expr::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_additive(&mut self) -> Result<Expr, QuickJsError> {
        let saved_depth = self.depth;
        let result = (|| {
            let mut left = self.parse_multiplicative()?;
            loop {
                let op = match self.peek() {
                    Token::Plus => BinOp::Add,
                    Token::Minus => BinOp::Sub,
                    _ => break,
                };
                self.depth += 1;
                if self.depth > MAX_PARSE_DEPTH {
                    return Err(QuickJsError::Parse(
                        "maximum nesting depth exceeded".to_owned(),
                    ));
                }
                self.advance();
                let right = self.parse_multiplicative()?;
                left = Expr::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, QuickJsError> {
        let saved_depth = self.depth;
        let result = (|| {
            let mut left = self.parse_unary()?;
            loop {
                let op = match self.peek() {
                    Token::Star => BinOp::Mul,
                    Token::Slash => BinOp::Div,
                    Token::Percent => BinOp::Mod,
                    _ => break,
                };
                self.depth += 1;
                if self.depth > MAX_PARSE_DEPTH {
                    return Err(QuickJsError::Parse(
                        "maximum nesting depth exceeded".to_owned(),
                    ));
                }
                self.advance();
                let right = self.parse_unary()?;
                left = Expr::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                };
            }
            Ok(left)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_unary(&mut self) -> Result<Expr, QuickJsError> {
        match self.peek() {
            Token::Minus | Token::Bang | Token::Typeof => {
                if self.depth >= MAX_PARSE_DEPTH {
                    return Err(QuickJsError::Parse(
                        "maximum nesting depth exceeded".to_owned(),
                    ));
                }
                let op = match self.advance() {
                    Token::Minus => UnaryOp::Neg,
                    Token::Bang => UnaryOp::Not,
                    Token::Typeof => UnaryOp::Typeof,
                    _ => unreachable!(),
                };
                self.depth += 1;
                let operand = self.parse_unary();
                self.depth -= 1;
                Ok(Expr::Unary {
                    op,
                    expr: Box::new(operand?),
                })
            }
            Token::PlusPlus => {
                self.advance();
                let name = self.expect_ident()?;
                Ok(Expr::AssignIdent {
                    name,
                    op: AssignOp::AddAssign,
                    value: Box::new(Expr::Number(1.0)),
                })
            }
            Token::MinusMinus => {
                self.advance();
                let name = self.expect_ident()?;
                Ok(Expr::AssignIdent {
                    name,
                    op: AssignOp::SubAssign,
                    value: Box::new(Expr::Number(1.0)),
                })
            }
            Token::New => {
                self.advance();
                let ctor = self.expect_ident()?;
                let args = if matches!(self.peek(), Token::LParen) {
                    self.parse_arg_list()?
                } else {
                    Vec::new()
                };
                Ok(Expr::New { ctor, args })
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, QuickJsError> {
        let saved_depth = self.depth;
        let result = (|| {
            let mut expr = self.parse_primary()?;
            loop {
                if self.eat(&Token::Dot) {
                    self.depth += 1;
                    if self.depth > MAX_PARSE_DEPTH {
                        return Err(QuickJsError::Parse(
                            "maximum nesting depth exceeded".to_owned(),
                        ));
                    }
                    let property = self.expect_ident()?;
                    expr = Expr::Member {
                        object: Box::new(expr),
                        property,
                    };
                } else if self.eat(&Token::LBracket) {
                    self.depth += 1;
                    if self.depth > MAX_PARSE_DEPTH {
                        return Err(QuickJsError::Parse(
                            "maximum nesting depth exceeded".to_owned(),
                        ));
                    }
                    let index = self.parse_expr()?;
                    self.expect(&Token::RBracket)?;
                    expr = Expr::Index {
                        object: Box::new(expr),
                        index: Box::new(index),
                    };
                } else if matches!(self.peek(), Token::LParen) {
                    self.depth += 1;
                    if self.depth > MAX_PARSE_DEPTH {
                        return Err(QuickJsError::Parse(
                            "maximum nesting depth exceeded".to_owned(),
                        ));
                    }
                    let args = self.parse_arg_list()?;
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        args,
                    };
                } else if self.eat(&Token::PlusPlus) {
                    if let Expr::Ident(name) = expr {
                        expr = Expr::AssignIdent {
                            name,
                            op: AssignOp::AddAssign,
                            value: Box::new(Expr::Number(1.0)),
                        };
                    } else {
                        return Err(QuickJsError::Parse("invalid ++ target".to_owned()));
                    }
                } else if self.eat(&Token::MinusMinus) {
                    if let Expr::Ident(name) = expr {
                        expr = Expr::AssignIdent {
                            name,
                            op: AssignOp::SubAssign,
                            value: Box::new(Expr::Number(1.0)),
                        };
                    } else {
                        return Err(QuickJsError::Parse("invalid -- target".to_owned()));
                    }
                } else {
                    break;
                }
            }
            Ok(expr)
        })();
        self.depth = saved_depth;
        result
    }

    fn parse_arg_list(&mut self) -> Result<Vec<Expr>, QuickJsError> {
        self.expect(&Token::LParen)?;
        let mut args = Vec::new();
        while !matches!(self.peek(), Token::RParen | Token::Eof) {
            args.push(self.parse_expr()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<Expr, QuickJsError> {
        match self.advance() {
            Token::Undefined => Ok(Expr::Undefined),
            Token::Null => Ok(Expr::Null),
            Token::True => Ok(Expr::Bool(true)),
            Token::False => Ok(Expr::Bool(false)),
            Token::Number(n) => Ok(Expr::Number(n)),
            Token::Str(s) => Ok(Expr::Str(s)),
            Token::Ident(name) => Ok(Expr::Ident(name)),
            Token::Function => {
                if matches!(self.peek(), Token::Ident(_)) {
                    let _ = self.advance();
                }
                let params = self.parse_param_list()?;
                let body = self.parse_block_stmts()?;
                Ok(Expr::Function { params, body })
            }
            Token::LParen => {
                let inner = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(inner)
            }
            Token::LBracket => {
                let mut items = Vec::new();
                while !matches!(self.peek(), Token::RBracket | Token::Eof) {
                    items.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RBracket)?;
                Ok(Expr::Array(items))
            }
            Token::LBrace => {
                let mut entries = Vec::new();
                while !matches!(self.peek(), Token::RBrace | Token::Eof) {
                    let key = match self.advance() {
                        Token::Ident(k) | Token::Str(k) => k,
                        Token::Default => "default".to_owned(),
                        other => {
                            return Err(QuickJsError::Parse(format!(
                                "expected object property key, found {other:?}"
                            )));
                        }
                    };
                    let val = if self.eat(&Token::Colon) {
                        self.parse_expr()?
                    } else {
                        Expr::Ident(key.clone())
                    };
                    entries.push((key, val));
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RBrace)?;
                Ok(Expr::Object(entries))
            }
            other => Err(QuickJsError::Parse(format!(
                "unexpected token in expression: {other:?}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// Evaluator + Memory Tracker + Interrupt Watchdog
// ---------------------------------------------------------------------------

enum ControlFlow {
    None(JsValue),
    Return(JsValue),
    Break,
    Continue,
}

/// Byte-accurate memory tracker enforcing `set_memory_limit(bytes)`.
#[derive(Debug, Clone)]
struct MemoryTracker {
    limit_bytes: usize,
    used_bytes: usize,
}

impl MemoryTracker {
    fn new(limit_bytes: usize) -> Self {
        Self {
            limit_bytes,
            used_bytes: 0,
        }
    }

    fn set_limit(&mut self, limit_bytes: usize) {
        self.limit_bytes = limit_bytes;
    }

    fn try_alloc(&mut self, bytes: usize) -> Result<(), QuickJsError> {
        let next = self.used_bytes.saturating_add(bytes);
        if next > self.limit_bytes {
            return Err(QuickJsError::MemoryLimitExceeded {
                limit_bytes: self.limit_bytes,
                current_bytes: self.used_bytes,
                attempted_bytes: bytes,
            });
        }
        self.used_bytes = next;
        Ok(())
    }

    fn release(&mut self, bytes: usize) {
        self.used_bytes = self.used_bytes.saturating_sub(bytes);
    }
}

/// Lightweight, zero-V8 embedded JS VM powering Tier 1 offline/default plugins.
pub struct LightweightJsVm {
    plugin_id: String,
    limits: QuickJsResourceLimits,
    memory: MemoryTracker,
    globals: HashMap<String, JsValue>,
    services: HashMap<String, JsFunction>,
    event_handlers: HashMap<String, Vec<JsFunction>>,
    dispose_handlers: Vec<JsFunction>,
    cached_config: JsValue,
    permission_checker: Option<Arc<PermissionChecker>>,
    host_service_call: Option<Arc<HostServiceCallFn>>,
    host_event_sink: Option<Arc<HostEventSinkFn>>,
    interrupt_handler: Option<InterruptHandler>,
    cancel_flag: Arc<AtomicBool>,
    total_steps: u64,
    exec_start: Instant,
    exec_steps: u64,
    call_depth: usize,
}

impl std::fmt::Debug for LightweightJsVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LightweightJsVm")
            .field("plugin_id", &self.plugin_id)
            .field("memory_used_bytes", &self.memory.used_bytes)
            .field("memory_limit_bytes", &self.memory.limit_bytes)
            .field("total_steps", &self.total_steps)
            .field("services", &self.services.len())
            .field("event_handlers", &self.event_handlers.len())
            .finish()
    }
}

impl LightweightJsVm {
    /// Creates a new isolated lightweight JS VM instance for `plugin_id`.
    pub fn new(plugin_id: impl Into<String>, limits: QuickJsResourceLimits) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            limits,
            memory: MemoryTracker::new(limits.memory_limit_bytes),
            globals: HashMap::new(),
            services: HashMap::new(),
            event_handlers: HashMap::new(),
            dispose_handlers: Vec::new(),
            cached_config: JsValue::Null,
            permission_checker: None,
            host_service_call: None,
            host_event_sink: None,
            interrupt_handler: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            total_steps: 0,
            exec_start: Instant::now(),
            exec_steps: 0,
            call_depth: 0,
        }
    }

    /// Updates the hard memory ceiling in bytes (`JS_SetMemoryLimit` equivalent).
    pub fn set_memory_limit(&mut self, bytes: usize) {
        self.limits.memory_limit_bytes = bytes;
        self.memory.set_limit(bytes);
    }

    /// Returns the configured hard memory ceiling in bytes.
    pub fn memory_limit_bytes(&self) -> usize {
        self.memory.limit_bytes
    }

    /// Returns currently tracked memory usage in bytes.
    pub fn memory_usage_bytes(&self) -> usize {
        self.memory.used_bytes
    }

    /// Installs a custom interrupt handler (`JS_SetInterruptHandler` equivalent).
    /// Returning `true` traps execution immediately with [`QuickJsError::Interrupted`].
    pub fn set_interrupt_handler(&mut self, handler: InterruptHandler) {
        self.interrupt_handler = Some(handler);
    }

    /// Updates the step and wall-time watchdog ceilings.
    pub fn set_execution_limits(&mut self, max_steps: u64, max_time: Duration) {
        self.limits.max_execution_steps = max_steps;
        self.limits.max_execution_time = max_time;
    }

    /// Returns a handle that can interrupt this VM asynchronously from another thread.
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_flag)
    }

    /// Attaches a compiled [`PermissionChecker`] enforced by `ctx.checkPermission(...)`.
    pub fn set_permission_checker(&mut self, checker: Arc<PermissionChecker>) {
        self.permission_checker = Some(checker);
    }

    /// Attaches plugin JSON configuration exposed via `ctx.config`.
    pub fn set_config(&mut self, config: serde_json::Value) {
        self.cached_config = JsValue::from_json(&config);
    }

    pub(crate) fn cached_config(&self) -> &JsValue {
        &self.cached_config
    }

    /// Attaches a host service bridge callback for `ctx.call(name, payload)`.
    pub fn set_host_service_call(&mut self, callback: Arc<HostServiceCallFn>) {
        self.host_service_call = Some(callback);
    }

    /// Attaches a host event sink callback for `ctx.emit(event, payload)`.
    pub fn set_host_event_sink(&mut self, sink: Arc<HostEventSinkFn>) {
        self.host_event_sink = Some(sink);
    }

    /// Returns total executed VM steps across the lifetime of this instance.
    pub fn total_steps(&self) -> u64 {
        self.total_steps
    }

    /// Returns the list of service names registered by this JS plugin via `ctx.provide`.
    pub fn registered_services(&self) -> Vec<String> {
        self.services.keys().cloned().collect()
    }

    /// Evaluates JS source code in this VM's global scope.
    pub fn eval(&mut self, source: &str) -> Result<JsValue, QuickJsError> {
        let tokens = tokenize(source)?;
        let mut parser = Parser::new(tokens);
        let stmts = parser.parse_program()?;
        self.begin_execution();
        let mut scopes: Vec<HashMap<String, JsValue>> = Vec::new();
        let mut last = JsValue::Undefined;
        for stmt in &stmts {
            match self.exec_stmt(stmt, &mut scopes)? {
                ControlFlow::None(v) => last = v,
                ControlFlow::Return(v) => return Ok(v),
                ControlFlow::Break | ControlFlow::Continue => {}
            }
        }
        Ok(last)
    }

    /// Calls a named global JS function (e.g. `setup`, `apply`, `dispose`).
    pub fn call_function(
        &mut self,
        name: &str,
        args: Vec<JsValue>,
    ) -> Result<JsValue, QuickJsError> {
        let func = match self.globals.get(name).cloned() {
            Some(JsValue::Function(f)) => f,
            _ => {
                return Err(QuickJsError::Runtime(format!(
                    "function `{name}` is not defined in plugin `{}`",
                    self.plugin_id
                )));
            }
        };
        self.begin_execution();
        self.invoke_js_fn(&func, args)
    }

    /// Returns `true` if a global function named `name` is defined.
    pub fn has_function(&self, name: &str) -> bool {
        matches!(self.globals.get(name), Some(JsValue::Function(_)))
    }

    /// Invokes a JS service handler registered via `ctx.provide(service_name, fn)`.
    pub fn invoke_service(
        &mut self,
        service_name: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, QuickJsError> {
        let func = self.services.get(service_name).cloned().ok_or_else(|| {
            QuickJsError::Runtime(format!(
                "service `{service_name}` not registered by plugin `{}`",
                self.plugin_id
            ))
        })?;
        self.begin_execution();
        let arg = JsValue::from_json(&payload);
        let result = self.invoke_js_fn(&func, vec![arg])?;
        Ok(result.to_json())
    }

    /// Dispatches an event payload to all local JS listeners registered via `ctx.on(event, fn)`.
    pub fn dispatch_event(
        &mut self,
        event_name: &str,
        payload: serde_json::Value,
    ) -> Result<usize, QuickJsError> {
        let handlers = self
            .event_handlers
            .get(event_name)
            .cloned()
            .unwrap_or_default();
        if handlers.is_empty() {
            return Ok(0);
        }
        self.begin_execution();
        let arg = JsValue::from_json(&payload);
        for handler in &handlers {
            self.invoke_js_fn(handler, vec![arg.clone()])?;
        }
        Ok(handlers.len())
    }

    /// Runs all registered `ctx.onDispose(...)` callbacks and optional global
    /// `dispose()` function, then clears VM state and releases tracked memory.
    pub fn dispose(&mut self) -> Result<(), QuickJsError> {
        let mut first_err: Option<QuickJsError> = None;
        let callbacks: Vec<JsFunction> = std::mem::take(&mut self.dispose_handlers);
        for cb in &callbacks {
            self.begin_execution();
            if let Err(err) = self.invoke_js_fn(cb, Vec::new())
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        if self.has_function("dispose")
            && let Err(err) = self.call_function("dispose", Vec::new())
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        self.services.clear();
        self.event_handlers.clear();
        self.globals.clear();
        self.memory.used_bytes = 0;
        first_err.map_or(Ok(()), Err)
    }

    fn begin_execution(&mut self) {
        self.exec_start = Instant::now();
        self.exec_steps = 0;
    }

    fn tick(&mut self) -> Result<(), QuickJsError> {
        self.exec_steps = self.exec_steps.saturating_add(1);
        self.total_steps = self.total_steps.saturating_add(1);

        if self.cancel_flag.load(Ordering::Relaxed) {
            return Err(QuickJsError::Interrupted {
                steps: self.exec_steps,
                elapsed: self.exec_start.elapsed(),
            });
        }

        if self.exec_steps > self.limits.max_execution_steps {
            return Err(QuickJsError::Interrupted {
                steps: self.exec_steps,
                elapsed: self.exec_start.elapsed(),
            });
        }

        let check_time_now = (self.exec_steps & 0xFF) == 0;
        if check_time_now {
            let elapsed = self.exec_start.elapsed();
            if elapsed > self.limits.max_execution_time {
                return Err(QuickJsError::Interrupted {
                    steps: self.exec_steps,
                    elapsed,
                });
            }
        }

        if let Some(ref handler) = self.interrupt_handler {
            let ctx = InterruptContext {
                steps: self.exec_steps,
                elapsed: self.exec_start.elapsed(),
                memory_bytes: self.memory.used_bytes,
            };
            if handler(&ctx) {
                return Err(QuickJsError::Interrupted {
                    steps: ctx.steps,
                    elapsed: ctx.elapsed,
                });
            }
        }

        Ok(())
    }

    fn pop_scope_and_release(&mut self, scopes: &mut Vec<HashMap<String, JsValue>>) {
        if let Some(popped) = scopes.pop() {
            let released: usize = popped
                .iter()
                .map(|(k, v)| k.len() + v.approx_bytes())
                .sum();
            self.memory.release(released);
        }
    }

    fn invoke_js_fn(
        &mut self,
        func: &JsFunction,
        args: Vec<JsValue>,
    ) -> Result<JsValue, QuickJsError> {
        if self.call_depth >= MAX_CALL_DEPTH {
            return Err(QuickJsError::Runtime(
                "maximum call stack size exceeded".to_owned(),
            ));
        }
        self.call_depth += 1;
        let result = self.invoke_js_fn_inner(func, args);
        self.call_depth -= 1;
        result
    }

    fn invoke_js_fn_inner(
        &mut self,
        func: &JsFunction,
        args: Vec<JsValue>,
    ) -> Result<JsValue, QuickJsError> {
        self.tick()?;
        let captured_bytes: usize = func.captured.iter().fold(0usize, |acc, (k, v)| {
            acc.saturating_add(k.len().saturating_add(v.approx_bytes()))
        });
        self.memory.try_alloc(captured_bytes)?;
        let mut frame = func.captured.clone();
        let mut charged = captured_bytes;
        for (idx, param) in func.params.iter().enumerate() {
            let val = args.get(idx).cloned().unwrap_or(JsValue::Undefined);
            let new_bytes = param.len().saturating_add(val.approx_bytes());
            let old_bytes = frame
                .get(param)
                .map_or(0, |prev| param.len().saturating_add(prev.approx_bytes()));
            if new_bytes >= old_bytes {
                let delta = new_bytes - old_bytes;
                if let Err(err) = self.memory.try_alloc(delta) {
                    self.memory.release(charged);
                    return Err(err);
                }
                charged = charged.saturating_add(delta);
            } else {
                let delta = old_bytes - new_bytes;
                self.memory.release(delta);
                charged = charged.saturating_sub(delta);
            }
            frame.insert(param.clone(), val);
        }
        let mut scopes = vec![frame];
        let outcome = (|| -> Result<JsValue, QuickJsError> {
            let mut ret = JsValue::Undefined;
            for stmt in &func.body {
                match self.exec_stmt(stmt, &mut scopes)? {
                    ControlFlow::None(_) => {}
                    ControlFlow::Return(v) => {
                        ret = v;
                        break;
                    }
                    ControlFlow::Break | ControlFlow::Continue => break,
                }
            }
            Ok(ret)
        })();
        if let Some(popped) = scopes.pop() {
            let remaining: usize = popped.iter().fold(0usize, |acc, (k, v)| {
                acc.saturating_add(k.len().saturating_add(v.approx_bytes()))
            });
            self.memory.release(remaining);
        }
        outcome
    }

    fn capture_scopes(
        &mut self,
        scopes: &[HashMap<String, JsValue>],
    ) -> Result<HashMap<String, JsValue>, QuickJsError> {
        let mut captured: HashMap<String, JsValue> = HashMap::new();
        let mut transient_bytes = 0usize;
        let res = (|| -> Result<(), QuickJsError> {
            for scope in scopes {
                for (k, v) in scope {
                    let new_bytes = 32usize
                        .saturating_add(k.len())
                        .saturating_add(v.approx_bytes());
                    let old_bytes = captured.get(k).map_or(0, |prev| {
                        32usize
                            .saturating_add(k.len())
                            .saturating_add(prev.approx_bytes())
                    });
                    if new_bytes >= old_bytes {
                        let delta = new_bytes - old_bytes;
                        self.memory.try_alloc(delta)?;
                        transient_bytes = transient_bytes.saturating_add(delta);
                    } else {
                        let delta = old_bytes - new_bytes;
                        self.memory.release(delta);
                        transient_bytes = transient_bytes.saturating_sub(delta);
                    }
                    captured.insert(k.clone(), v.clone());
                }
            }
            Ok(())
        })();
        self.memory.release(transient_bytes);
        res?;
        Ok(captured)
    }

    fn eval_expr_list_bounded(
        &mut self,
        exprs: &[Expr],
        scopes: &mut Vec<HashMap<String, JsValue>>,
    ) -> Result<(Vec<JsValue>, usize), QuickJsError> {
        let mut out = Vec::with_capacity(exprs.len());
        let mut transient_bytes = 0usize;
        for expr in exprs {
            let val = match self.eval_expr(expr, scopes) {
                Ok(v) => v,
                Err(err) => {
                    self.memory.release(transient_bytes);
                    return Err(err);
                }
            };
            let bytes = val.approx_bytes();
            if let Err(err) = self.memory.try_alloc(bytes) {
                self.memory.release(transient_bytes);
                return Err(err);
            }
            transient_bytes = transient_bytes.saturating_add(bytes);
            out.push(val);
        }
        Ok((out, transient_bytes))
    }

    fn set_binding(
        &mut self,
        scopes: &mut [HashMap<String, JsValue>],
        name: String,
        value: JsValue,
        declare_local: bool,
    ) -> Result<(), QuickJsError> {
        let new_bytes = name.len() + value.approx_bytes();
        if declare_local {
            if let Some(scope) = scopes.last_mut() {
                let old_bytes = scope.get(&name).map_or(0, |v| name.len() + v.approx_bytes());
                if new_bytes > old_bytes {
                    self.memory.try_alloc(new_bytes - old_bytes)?;
                } else {
                    self.memory.release(old_bytes - new_bytes);
                }
                scope.insert(name, value);
                return Ok(());
            }
        } else {
            for scope in scopes.iter_mut().rev() {
                if let Some(slot) = scope.get_mut(&name) {
                    let old_bytes = slot.approx_bytes();
                    let val_bytes = value.approx_bytes();
                    if val_bytes > old_bytes {
                        self.memory.try_alloc(val_bytes - old_bytes)?;
                    } else {
                        self.memory.release(old_bytes - val_bytes);
                    }
                    *slot = value;
                    return Ok(());
                }
            }
        }

        let old_bytes = self
            .globals
            .get(&name)
            .map_or(0, |v| name.len() + v.approx_bytes());
        if new_bytes > old_bytes {
            self.memory.try_alloc(new_bytes - old_bytes)?;
        } else {
            self.memory.release(old_bytes - new_bytes);
        }
        self.globals.insert(name, value);
        Ok(())
    }

    fn get_binding(&self, scopes: &[HashMap<String, JsValue>], name: &str) -> JsValue {
        if name == "ctx" || name == "cordis" {
            let mut obj = HashMap::new();
            obj.insert("pluginId".to_owned(), JsValue::String(self.plugin_id.clone()));
            obj.insert("config".to_owned(), self.cached_config.clone());
            return JsValue::Object(obj);
        }
        for scope in scopes.iter().rev() {
            if let Some(val) = scope.get(name) {
                return val.clone();
            }
        }
        self.globals
            .get(name)
            .cloned()
            .unwrap_or(JsValue::Undefined)
    }

    fn get_binding_ref<'a>(
        scopes: &'a [HashMap<String, JsValue>],
        globals: &'a HashMap<String, JsValue>,
        name: &str,
    ) -> Option<&'a JsValue> {
        for scope in scopes.iter().rev() {
            if let Some(val) = scope.get(name) {
                return Some(val);
            }
        }
        globals.get(name)
    }

    fn get_binding_mut<'a>(
        scopes: &'a mut [HashMap<String, JsValue>],
        globals: &'a mut HashMap<String, JsValue>,
        name: &str,
    ) -> Option<&'a mut JsValue> {
        for scope in scopes.iter_mut().rev() {
            if let Some(val) = scope.get_mut(name) {
                return Some(val);
            }
        }
        globals.get_mut(name)
    }

    fn exec_stmt(
        &mut self,
        stmt: &Stmt,
        scopes: &mut Vec<HashMap<String, JsValue>>,
    ) -> Result<ControlFlow, QuickJsError> {
        self.tick()?;
        match stmt {
            Stmt::VarDecl { name, init } => {
                let val = match init {
                    Some(expr) => self.eval_expr(expr, scopes)?,
                    None => JsValue::Undefined,
                };
                self.set_binding(scopes, name.clone(), val, true)?;
                Ok(ControlFlow::None(JsValue::Undefined))
            }
            Stmt::FnDecl { name, params, body } => {
                let captured = self.capture_scopes(scopes)?;
                let func = JsValue::Function(JsFunction {
                    name: Some(name.clone()),
                    params: params.clone(),
                    body: body.clone(),
                    captured,
                });
                self.set_binding(scopes, name.clone(), func, true)?;
                Ok(ControlFlow::None(JsValue::Undefined))
            }
            Stmt::Block(stmts) => {
                scopes.push(HashMap::new());
                let outcome = (|| -> Result<ControlFlow, QuickJsError> {
                    let mut result = ControlFlow::None(JsValue::Undefined);
                    for s in stmts {
                        match self.exec_stmt(s, scopes)? {
                            ControlFlow::None(v) => result = ControlFlow::None(v),
                            flow => {
                                result = flow;
                                break;
                            }
                        }
                    }
                    Ok(result)
                })();
                self.pop_scope_and_release(scopes);
                outcome
            }
            Stmt::If {
                cond,
                then_branch,
                else_branch,
            } => {
                if self.eval_expr(cond, scopes)?.is_truthy() {
                    self.exec_stmt(then_branch, scopes)
                } else if let Some(else_stmt) = else_branch {
                    self.exec_stmt(else_stmt, scopes)
                } else {
                    Ok(ControlFlow::None(JsValue::Undefined))
                }
            }
            Stmt::While { cond, body } => {
                while self.eval_expr(cond, scopes)?.is_truthy() {
                    self.tick()?;
                    match self.exec_stmt(body, scopes)? {
                        ControlFlow::None(_) | ControlFlow::Continue => {}
                        ControlFlow::Break => break,
                        ControlFlow::Return(v) => return Ok(ControlFlow::Return(v)),
                    }
                }
                Ok(ControlFlow::None(JsValue::Undefined))
            }
            Stmt::For {
                init,
                cond,
                update,
                body,
            } => {
                scopes.push(HashMap::new());
                let outcome = (|| -> Result<ControlFlow, QuickJsError> {
                    if let Some(init_stmt) = init {
                        let _ = self.exec_stmt(init_stmt, scopes)?;
                    }
                    let mut ret_flow = ControlFlow::None(JsValue::Undefined);
                    loop {
                        self.tick()?;
                        if let Some(cond_expr) = cond
                            && !self.eval_expr(cond_expr, scopes)?.is_truthy()
                        {
                            break;
                        }
                        match self.exec_stmt(body, scopes)? {
                            ControlFlow::None(_) | ControlFlow::Continue => {}
                            ControlFlow::Break => break,
                            ControlFlow::Return(v) => {
                                ret_flow = ControlFlow::Return(v);
                                break;
                            }
                        }
                        if let Some(upd) = update {
                            let _ = self.eval_expr(upd, scopes)?;
                        }
                    }
                    Ok(ret_flow)
                })();
                self.pop_scope_and_release(scopes);
                outcome
            }
            Stmt::Return(expr) => {
                let val = match expr {
                    Some(e) => self.eval_expr(e, scopes)?,
                    None => JsValue::Undefined,
                };
                Ok(ControlFlow::Return(val))
            }
            Stmt::Break => Ok(ControlFlow::Break),
            Stmt::Continue => Ok(ControlFlow::Continue),
            Stmt::Throw(expr) => {
                let val = self.eval_expr(expr, scopes)?;
                Err(QuickJsError::Runtime(format!(
                    "uncaught exception: {}",
                    val.to_js_string()
                )))
            }
            Stmt::Expr(expr) => {
                let val = self.eval_expr(expr, scopes)?;
                Ok(ControlFlow::None(val))
            }
        }
    }

    fn eval_expr(
        &mut self,
        expr: &Expr,
        scopes: &mut Vec<HashMap<String, JsValue>>,
    ) -> Result<JsValue, QuickJsError> {
        match expr {
            Expr::Undefined => Ok(JsValue::Undefined),
            Expr::Null => Ok(JsValue::Null),
            Expr::Bool(b) => Ok(JsValue::Bool(*b)),
            Expr::Number(n) => Ok(JsValue::Number(*n)),
            Expr::Str(s) => Ok(JsValue::String(s.clone())),
            Expr::Ident(name) => Ok(self.get_binding(scopes, name)),
            Expr::Array(items) => {
                let (out, transient_bytes) = self.eval_expr_list_bounded(items, scopes)?;
                self.memory.release(transient_bytes);
                Ok(JsValue::Array(out))
            }
            Expr::Object(entries) => {
                let mut map: HashMap<String, JsValue> = HashMap::with_capacity(entries.len());
                let mut transient_bytes = 0usize;
                let res = (|| -> Result<(), QuickJsError> {
                    for (k, v_expr) in entries {
                        let val = self.eval_expr(v_expr, scopes)?;
                        let new_bytes = 32usize
                            .saturating_add(k.len())
                            .saturating_add(val.approx_bytes());
                        let old_bytes = map.get(k).map_or(0, |prev| {
                            32usize
                                .saturating_add(k.len())
                                .saturating_add(prev.approx_bytes())
                        });
                        if new_bytes >= old_bytes {
                            let delta = new_bytes - old_bytes;
                            self.memory.try_alloc(delta)?;
                            transient_bytes = transient_bytes.saturating_add(delta);
                        } else {
                            let delta = old_bytes - new_bytes;
                            self.memory.release(delta);
                            transient_bytes = transient_bytes.saturating_sub(delta);
                        }
                        map.insert(k.clone(), val);
                    }
                    Ok(())
                })();
                self.memory.release(transient_bytes);
                res?;
                Ok(JsValue::Object(map))
            }
            Expr::Function { params, body } => {
                let captured = self.capture_scopes(scopes)?;
                Ok(JsValue::Function(JsFunction {
                    name: None,
                    params: params.clone(),
                    body: body.clone(),
                    captured,
                }))
            }
            Expr::Unary { op, expr } => {
                let val = self.eval_expr(expr, scopes)?;
                Ok(match op {
                    UnaryOp::Neg => JsValue::Number(-val.to_number()),
                    UnaryOp::Not => JsValue::Bool(!val.is_truthy()),
                    UnaryOp::Typeof => JsValue::String(
                        match val {
                            JsValue::Undefined => "undefined",
                            JsValue::Null | JsValue::Object(_) | JsValue::Array(_) | JsValue::Bytes(_) => "object",
                            JsValue::Bool(_) => "boolean",
                            JsValue::Number(_) => "number",
                            JsValue::String(_) => "string",
                            JsValue::Function(_) => "function",
                        }
                        .to_owned(),
                    ),
                })
            }
            Expr::Binary { left, op, right } => {
                if *op == BinOp::And {
                    let l = self.eval_expr(left, scopes)?;
                    return if !l.is_truthy() {
                        Ok(l)
                    } else {
                        self.eval_expr(right, scopes)
                    };
                }
                if *op == BinOp::Or {
                    let l = self.eval_expr(left, scopes)?;
                    return if l.is_truthy() {
                        Ok(l)
                    } else {
                        self.eval_expr(right, scopes)
                    };
                }
                let l = self.eval_expr(left, scopes)?;
                let r = self.eval_expr(right, scopes)?;
                match op {
                    BinOp::Add => match (&l, &r) {
                        (JsValue::String(a), _) => {
                            let b = r.to_js_string();
                            let total = a.len().saturating_add(b.len());
                            self.memory.try_alloc(total)?;
                            let mut s = String::with_capacity(total);
                            s.push_str(a);
                            s.push_str(&b);
                            self.memory.release(total);
                            Ok(JsValue::String(s))
                        }
                        (_, JsValue::String(b)) => {
                            let a = l.to_js_string();
                            let total = a.len().saturating_add(b.len());
                            self.memory.try_alloc(total)?;
                            let mut s = String::with_capacity(total);
                            s.push_str(&a);
                            s.push_str(b);
                            self.memory.release(total);
                            Ok(JsValue::String(s))
                        }
                        _ => Ok(JsValue::Number(l.to_number() + r.to_number())),
                    },
                    BinOp::Sub => Ok(JsValue::Number(l.to_number() - r.to_number())),
                    BinOp::Mul => Ok(JsValue::Number(l.to_number() * r.to_number())),
                    BinOp::Div => Ok(JsValue::Number(l.to_number() / r.to_number())),
                    BinOp::Mod => Ok(JsValue::Number(l.to_number() % r.to_number())),
                    BinOp::Eq => Ok(JsValue::Bool(l.strict_eq(&r))),
                    BinOp::NotEq => Ok(JsValue::Bool(!l.strict_eq(&r))),
                    BinOp::Lt => Ok(JsValue::Bool(l.to_number() < r.to_number())),
                    BinOp::LtEq => Ok(JsValue::Bool(l.to_number() <= r.to_number())),
                    BinOp::Gt => Ok(JsValue::Bool(l.to_number() > r.to_number())),
                    BinOp::GtEq => Ok(JsValue::Bool(l.to_number() >= r.to_number())),
                    BinOp::And | BinOp::Or => unreachable!(),
                }
            }
            Expr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                if self.eval_expr(cond, scopes)?.is_truthy() {
                    self.eval_expr(then_expr, scopes)
                } else {
                    self.eval_expr(else_expr, scopes)
                }
            }
            Expr::AssignIdent { name, op, value } => {
                let rhs = self.eval_expr(value, scopes)?;
                let final_val = match op {
                    AssignOp::Assign => rhs,
                    AssignOp::AddAssign => {
                        let cur = self.get_binding(scopes, name);
                        match (&cur, &rhs) {
                            (JsValue::String(a), _) => {
                                let b = rhs.to_js_string();
                                let total = a.len().saturating_add(b.len());
                                self.memory.try_alloc(total)?;
                                let mut s = String::with_capacity(total);
                                s.push_str(a);
                                s.push_str(&b);
                                self.memory.release(total);
                                JsValue::String(s)
                            }
                            _ => JsValue::Number(cur.to_number() + rhs.to_number()),
                        }
                    }
                    AssignOp::SubAssign => {
                        let cur = self.get_binding(scopes, name);
                        JsValue::Number(cur.to_number() - rhs.to_number())
                    }
                    AssignOp::MulAssign => {
                        let cur = self.get_binding(scopes, name);
                        JsValue::Number(cur.to_number() * rhs.to_number())
                    }
                };
                self.set_binding(scopes, name.clone(), final_val.clone(), false)?;
                Ok(final_val)
            }
            Expr::AssignMember {
                object,
                property,
                value,
            } => {
                let rhs = self.eval_expr(value, scopes)?;
                if let Expr::Ident(obj_name) = object.as_ref()
                    && obj_name != "ctx"
                    && obj_name != "cordis"
                    && let Some(JsValue::Object(map)) =
                        Self::get_binding_mut(scopes, &mut self.globals, obj_name)
                {
                    let old_bytes = map.get(property).map_or(0, |v| {
                        32usize
                            .saturating_add(property.len())
                            .saturating_add(v.approx_bytes())
                    });
                    let new_bytes = 32usize
                        .saturating_add(property.len())
                        .saturating_add(rhs.approx_bytes());
                    if new_bytes > old_bytes {
                        self.memory.try_alloc(new_bytes - old_bytes)?;
                    } else {
                        self.memory.release(old_bytes - new_bytes);
                    }
                    map.insert(property.clone(), rhs.clone());
                    return Ok(rhs);
                }
                Ok(rhs)
            }
            Expr::AssignIndex {
                object,
                index,
                value,
            } => {
                let idx_val = self.eval_expr(index, scopes)?;
                let rhs = self.eval_expr(value, scopes)?;
                if let Expr::Ident(obj_name) = object.as_ref()
                    && obj_name != "ctx"
                    && obj_name != "cordis"
                    && let Some(slot) = Self::get_binding_mut(scopes, &mut self.globals, obj_name)
                {
                    match (slot, &idx_val) {
                        (JsValue::Array(arr), JsValue::Number(n))
                            if n.is_finite() && *n >= 0.0 =>
                        {
                            let idx = *n as usize;
                            if idx >= arr.len() {
                                let Some(new_len) = idx.checked_add(1) else {
                                    return Err(QuickJsError::Runtime(
                                        "array index out of range".to_owned(),
                                    ));
                                };
                                let extra = new_len.saturating_sub(arr.len());
                                let pad_bytes = extra
                                    .saturating_sub(1)
                                    .saturating_mul(JsValue::Undefined.approx_bytes());
                                let added = pad_bytes.saturating_add(rhs.approx_bytes());
                                self.memory.try_alloc(added)?;
                                arr.resize(new_len, JsValue::Undefined);
                                arr[idx] = rhs.clone();
                            } else {
                                let old_bytes = arr[idx].approx_bytes();
                                let new_bytes = rhs.approx_bytes();
                                if new_bytes > old_bytes {
                                    self.memory.try_alloc(new_bytes - old_bytes)?;
                                } else {
                                    self.memory.release(old_bytes - new_bytes);
                                }
                                arr[idx] = rhs.clone();
                            }
                            return Ok(rhs);
                        }
                        (JsValue::Object(map), _) => {
                            let key = idx_val.to_js_string();
                            let old_bytes = map.get(&key).map_or(0, |v| {
                                32usize
                                    .saturating_add(key.len())
                                    .saturating_add(v.approx_bytes())
                            });
                            let new_bytes = 32usize
                                .saturating_add(key.len())
                                .saturating_add(rhs.approx_bytes());
                            if new_bytes > old_bytes {
                                self.memory.try_alloc(new_bytes - old_bytes)?;
                            } else {
                                self.memory.release(old_bytes - new_bytes);
                            }
                            map.insert(key, rhs.clone());
                            return Ok(rhs);
                        }
                        _ => {}
                    }
                }
                Ok(rhs)
            }
            Expr::Member { object, property } => {
                let read_member = |obj: &JsValue| match obj {
                    JsValue::Object(map) => {
                        map.get(property).cloned().unwrap_or(JsValue::Undefined)
                    }
                    JsValue::Array(arr) if property == "length" => {
                        JsValue::Number(arr.len() as f64)
                    }
                    JsValue::Bytes(b) if property == "length" || property == "byteLength" => {
                        JsValue::Number(b.len() as f64)
                    }
                    JsValue::String(s) if property == "length" => {
                        JsValue::Number(s.len() as f64)
                    }
                    _ => JsValue::Undefined,
                };
                if let Expr::Ident(name) = object.as_ref()
                    && name != "ctx"
                    && name != "cordis"
                {
                    return Ok(Self::get_binding_ref(scopes, &self.globals, name)
                        .map_or(JsValue::Undefined, read_member));
                }
                let obj = self.eval_expr(object, scopes)?;
                Ok(read_member(&obj))
            }
            Expr::Index { object, index } => {
                let read_index = |obj: &JsValue, idx: JsValue| match (obj, idx) {
                    (JsValue::Array(arr), JsValue::Number(n)) if n >= 0.0 => {
                        arr.get(n as usize).cloned().unwrap_or(JsValue::Undefined)
                    }
                    (JsValue::Bytes(b), JsValue::Number(n)) if n >= 0.0 => b
                        .get(n as usize)
                        .map(|byte| JsValue::Number(f64::from(*byte)))
                        .unwrap_or(JsValue::Undefined),
                    (JsValue::Object(map), key) => map
                        .get(&key.to_js_string())
                        .cloned()
                        .unwrap_or(JsValue::Undefined),
                    _ => JsValue::Undefined,
                };
                if let Expr::Ident(name) = object.as_ref()
                    && name != "ctx"
                    && name != "cordis"
                {
                    let idx = self.eval_expr(index, scopes)?;
                    return Ok(Self::get_binding_ref(scopes, &self.globals, name)
                        .map_or(JsValue::Undefined, |obj| read_index(obj, idx)));
                }
                let obj = self.eval_expr(object, scopes)?;
                let idx = self.eval_expr(index, scopes)?;
                Ok(read_index(&obj, idx))
            }
            Expr::New { ctor, args } => {
                let (eval_args, args_bytes) = self.eval_expr_list_bounded(args, scopes)?;
                let res = match ctor.as_str() {
                    "Uint8Array" => {
                        let len = eval_args
                            .first()
                            .map_or(0usize, |v| v.to_number().max(0.0) as usize);
                        let alloc_bytes = 24usize.saturating_add(len);
                        self.memory.try_alloc(alloc_bytes).map(|()| {
                            let buf = vec![0u8; len];
                            self.memory.release(alloc_bytes);
                            JsValue::Bytes(buf)
                        })
                    }
                    "Array" => {
                        let len = eval_args
                            .first()
                            .map_or(0usize, |v| v.to_number().max(0.0) as usize);
                        let alloc_bytes = 24usize.saturating_add(len.saturating_mul(16));
                        self.memory.try_alloc(alloc_bytes).map(|()| {
                            let arr = vec![JsValue::Undefined; len];
                            self.memory.release(alloc_bytes);
                            JsValue::Array(arr)
                        })
                    }
                    other => Err(QuickJsError::Runtime(format!(
                        "unsupported constructor `new {other}`"
                    ))),
                };
                drop(eval_args);
                self.memory.release(args_bytes);
                res
            }
            Expr::Call { callee, args } => self.eval_call(callee, args, scopes),
        }
    }

    fn eval_call(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        scopes: &mut Vec<HashMap<String, JsValue>>,
    ) -> Result<JsValue, QuickJsError> {
        // Method / host-bridge dispatch
        if let Expr::Member { object, property } = callee {
            // Host bridge: `ctx.<method>(...)` or `cordis.<method>(...)`
            if let Expr::Ident(obj_name) = object.as_ref()
                && (obj_name == "ctx" || obj_name == "cordis")
            {
                let (eval_args, args_bytes) = self.eval_expr_list_bounded(args, scopes)?;
                let res = self.eval_host_bridge_call(property, eval_args);
                self.memory.release(args_bytes);
                return res;
            }

            // Built-in `JSON.stringify` / `JSON.parse`
            if let Expr::Ident(obj_name) = object.as_ref()
                && obj_name == "JSON"
            {
                let (eval_args, args_bytes) = self.eval_expr_list_bounded(args, scopes)?;
                let res = match property.as_str() {
                    "stringify" => {
                        let val = eval_args.first().cloned().unwrap_or(JsValue::Undefined);
                        match serde_json::to_string(&val.to_json()) {
                            Ok(s) => {
                                let out_val = JsValue::String(s);
                                let out_bytes = out_val.approx_bytes();
                                match self.memory.try_alloc(out_bytes) {
                                    Ok(()) => {
                                        self.memory.release(out_bytes);
                                        Ok(out_val)
                                    }
                                    Err(err) => Err(err),
                                }
                            }
                            Err(e) => Err(QuickJsError::Runtime(e.to_string())),
                        }
                    }
                    "parse" => {
                        let raw = eval_args
                            .first()
                            .map(JsValue::to_js_string)
                            .unwrap_or_default();
                        match serde_json::from_str::<serde_json::Value>(&raw) {
                            Ok(parsed) => {
                                let out_val = JsValue::from_json(&parsed);
                                let out_bytes = out_val.approx_bytes();
                                match self.memory.try_alloc(out_bytes) {
                                    Ok(()) => {
                                        self.memory.release(out_bytes);
                                        Ok(out_val)
                                    }
                                    Err(err) => Err(err),
                                }
                            }
                            Err(e) => Err(QuickJsError::Runtime(format!("JSON.parse failed: {e}"))),
                        }
                    }
                    other => Err(QuickJsError::Runtime(format!(
                        "JSON.{other} is not a function"
                    ))),
                };
                drop(eval_args);
                self.memory.release(args_bytes);
                return res;
            }

            // Mutating array push on variable binding: `arr.push(x)`
            if property == "push"
                && let Expr::Ident(arr_name) = object.as_ref()
            {
                let (eval_args, args_bytes) = self.eval_expr_list_bounded(args, scopes)?;
                if let Some(JsValue::Array(arr)) =
                    Self::get_binding_mut(scopes, &mut self.globals, arr_name)
                {
                    arr.extend(eval_args);
                    return Ok(JsValue::Number(arr.len() as f64));
                }
                drop(eval_args);
                self.memory.release(args_bytes);
            }

            // String methods: `str.repeat(n)`
            if property == "repeat" {
                let target = self.eval_expr(object, scopes)?;
                let (eval_args, args_bytes) = self.eval_expr_list_bounded(args, scopes)?;
                if let JsValue::String(s) = target {
                    let count = eval_args
                        .first()
                        .map_or(0usize, |v| v.to_number().max(0.0) as usize);
                    let alloc_bytes = 24usize.saturating_add(s.len().saturating_mul(count));
                    let res = self.memory.try_alloc(alloc_bytes).map(|()| {
                        let repeated = s.repeat(count);
                        self.memory.release(alloc_bytes);
                        JsValue::String(repeated)
                    });
                    drop(eval_args);
                    self.memory.release(args_bytes);
                    return res;
                }
                drop(eval_args);
                self.memory.release(args_bytes);
            }
        }

        // Standard function call
        let callee_val = self.eval_expr(callee, scopes)?;
        let (eval_args, args_bytes) = self.eval_expr_list_bounded(args, scopes)?;
        let res = match callee_val {
            JsValue::Function(func) => self.invoke_js_fn(&func, eval_args),
            other => Err(QuickJsError::Runtime(format!(
                "attempted to call non-function value `{}`",
                other.to_js_string()
            ))),
        };
        self.memory.release(args_bytes);
        res
    }

    fn eval_host_bridge_call(
        &mut self,
        method: &str,
        args: Vec<JsValue>,
    ) -> Result<JsValue, QuickJsError> {
        match method {
            "provide" => {
                let name = args
                    .first()
                    .map(JsValue::to_js_string)
                    .ok_or_else(|| QuickJsError::Runtime("ctx.provide requires a service name".to_owned()))?;
                let func = match args.get(1) {
                    Some(JsValue::Function(f)) => f.clone(),
                    _ => {
                        return Err(QuickJsError::Runtime(
                            "ctx.provide requires a handler function".to_owned(),
                        ));
                    }
                };
                let new_bytes = name.len().saturating_add(func.approx_bytes());
                let old_bytes = self
                    .services
                    .get(&name)
                    .map_or(0, |old| name.len().saturating_add(old.approx_bytes()));
                if new_bytes >= old_bytes {
                    self.memory.try_alloc(new_bytes - old_bytes)?;
                } else {
                    self.memory.release(old_bytes - new_bytes);
                }
                self.services.insert(name, func);
                Ok(JsValue::Undefined)
            }
            "call" => {
                let name = args
                    .first()
                    .map(JsValue::to_js_string)
                    .ok_or_else(|| QuickJsError::Runtime("ctx.call requires a service name".to_owned()))?;
                if let Some(local_fn) = self.services.get(&name).cloned() {
                    let js_payload = args.into_iter().nth(1).unwrap_or(JsValue::Null);
                    return self.invoke_js_fn(&local_fn, vec![js_payload]);
                }
                if let Some(ref host_call) = self.host_service_call {
                    let payload = args
                        .get(1)
                        .map(JsValue::to_json)
                        .unwrap_or(serde_json::Value::Null);
                    let res = host_call(&name, payload).map_err(QuickJsError::Runtime)?;
                    return Ok(JsValue::from_json(&res));
                }
                Err(QuickJsError::Runtime(format!(
                    "service `{name}` not found"
                )))
            }
            "on" => {
                let event = args
                    .first()
                    .map(JsValue::to_js_string)
                    .ok_or_else(|| QuickJsError::Runtime("ctx.on requires an event name".to_owned()))?;
                let func = match args.get(1) {
                    Some(JsValue::Function(f)) => f.clone(),
                    _ => {
                        return Err(QuickJsError::Runtime(
                            "ctx.on requires a listener function".to_owned(),
                        ));
                    }
                };
                self.memory
                    .try_alloc(event.len().saturating_add(func.approx_bytes()))?;
                self.event_handlers.entry(event).or_default().push(func);
                Ok(JsValue::Undefined)
            }
            "emit" => {
                let event = args
                    .first()
                    .map(JsValue::to_js_string)
                    .ok_or_else(|| QuickJsError::Runtime("ctx.emit requires an event name".to_owned()))?;
                let js_payload = args.into_iter().nth(1).unwrap_or(JsValue::Null);
                let listeners = self.event_handlers.get(&event).cloned().unwrap_or_default();
                for listener in &listeners {
                    self.invoke_js_fn(listener, vec![js_payload.clone()])?;
                }
                if let Some(ref sink) = self.host_event_sink {
                    sink(&event, js_payload.to_json());
                }
                Ok(JsValue::Number(listeners.len() as f64))
            }
            "onDispose" => {
                let func = match args.first() {
                    Some(JsValue::Function(f)) => f.clone(),
                    _ => {
                        return Err(QuickJsError::Runtime(
                            "ctx.onDispose requires a callback function".to_owned(),
                        ));
                    }
                };
                self.memory.try_alloc(func.approx_bytes())?;
                self.dispose_handlers.push(func);
                Ok(JsValue::Undefined)
            }
            "checkPermission" => {
                let perm_id = args
                    .first()
                    .map(JsValue::to_js_string)
                    .ok_or_else(|| {
                        QuickJsError::Runtime("ctx.checkPermission requires a permission ID".to_owned())
                    })?;
                let Some(ref checker) = self.permission_checker else {
                    return Err(QuickJsError::PermissionDenied(format!(
                        "plugin `{}` has no PermissionChecker attached (fail-closed on `{perm_id}`)",
                        self.plugin_id
                    )));
                };
                checker
                    .check_permission(&perm_id)
                    .map_err(|err| QuickJsError::PermissionDenied(err.to_string()))?;
                Ok(JsValue::Bool(true))
            }
            other => Err(QuickJsError::Runtime(format!(
                "ctx.{other} is not a function"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_rejects_excessive_nesting_depth() {
        let mut vm = LightweightJsVm::new("depth-parse-test", QuickJsResourceLimits::default());
        let deep_expr = format!("{}1{}", "(".repeat(MAX_PARSE_DEPTH + 10), ")".repeat(MAX_PARSE_DEPTH + 10));
        let err = vm.eval(&deep_expr).expect_err("deep expr must fail");
        assert!(
            matches!(err, QuickJsError::Parse(ref msg) if msg.contains("maximum nesting depth exceeded")),
            "unexpected error: {err:?}"
        );

        let deep_blocks = format!("{}let x = 1;{}", "{".repeat(MAX_PARSE_DEPTH + 10), "}".repeat(MAX_PARSE_DEPTH + 10));
        let err = vm.eval(&deep_blocks).expect_err("deep blocks must fail");
        assert!(
            matches!(err, QuickJsError::Parse(ref msg) if msg.contains("maximum nesting depth exceeded")),
            "unexpected error: {err:?}"
        );

        assert!(matches!(vm.eval("(((1 + 2)))").expect("shallow expr"), JsValue::Number(n) if (n - 3.0).abs() < f64::EPSILON));
    }

    #[test]
    fn vm_rejects_unbounded_recursion_and_recovers_call_depth() {
        let mut vm = LightweightJsVm::new("depth-call-test", QuickJsResourceLimits::default());
        vm.eval("function boom() { return boom(); } function ok() { return 7; }")
            .expect("define functions");
        let err = vm
            .call_function("boom", Vec::new())
            .expect_err("unbounded recursion must fail");
        assert!(
            matches!(err, QuickJsError::Runtime(ref msg) if msg.contains("maximum call stack size exceeded")),
            "unexpected error: {err:?}"
        );
        // Verify call_depth was unwound cleanly after the error.
        assert!(matches!(
            vm.call_function("ok", Vec::new()).expect("subsequent call succeeds"),
            JsValue::Number(n) if (n - 7.0).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn parser_rejects_excessive_unary_binary_and_postfix_chains() {
        let mut vm = LightweightJsVm::new("chain-depth-test", QuickJsResourceLimits::default());

        let deep_unary = format!("{}1", "!".repeat(1000));
        let err = vm.eval(&deep_unary).expect_err("deep unary chain must fail");
        assert!(
            matches!(err, QuickJsError::Parse(ref msg) if msg.contains("maximum nesting depth exceeded")),
            "unexpected error for unary chain: {err:?}"
        );

        let deep_binary = format!("{}1", "1 + ".repeat(200));
        let err = vm.eval(&deep_binary).expect_err("deep binary chain must fail");
        assert!(
            matches!(err, QuickJsError::Parse(ref msg) if msg.contains("maximum nesting depth exceeded")),
            "unexpected error for binary chain: {err:?}"
        );

        let deep_postfix = format!("a{}", ".b".repeat(200));
        let err = vm.eval(&deep_postfix).expect_err("deep postfix chain must fail");
        assert!(
            matches!(err, QuickJsError::Parse(ref msg) if msg.contains("maximum nesting depth exceeded")),
            "unexpected error for postfix chain: {err:?}"
        );

        // Normal short chains still parse and evaluate cleanly.
        assert!(matches!(vm.eval("!!1").expect("short unary"), JsValue::Bool(true)));
        assert!(matches!(
            vm.eval("1 + 2 + 3").expect("short binary"),
            JsValue::Number(n) if (n - 6.0).abs() < f64::EPSILON
        ));
        assert!(matches!(
            vm.eval("let a = { b: { c: 42 } }; a.b.c").expect("short postfix"),
            JsValue::Number(n) if (n - 42.0).abs() < f64::EPSILON
        ));

        // Nested postfix chains (each shorter than MAX_PARSE_DEPTH individually)
        // must propagate accumulated depth into inner index expressions.
        let half = MAX_PARSE_DEPTH / 2 + 4;
        let nested_postfix = format!("a{}[a{}]", ".b".repeat(half), ".b".repeat(half));
        let err = vm
            .eval(&nested_postfix)
            .expect_err("nested postfix+index chain must fail");
        assert!(
            matches!(err, QuickJsError::Parse(ref msg) if msg.contains("maximum nesting depth exceeded")),
            "unexpected error for nested postfix chain: {err:?}"
        );
    }

    #[test]
    fn closure_captured_bytes_are_charged_to_memory_tracker() {
        let limits = QuickJsResourceLimits {
            memory_limit_bytes: 32 * 1024,
            ..QuickJsResourceLimits::default()
        };

        // Capturing a block-scoped Uint8Array in closures retained in an array must hit the limit.
        let mut vm_arr = LightweightJsVm::new("closure-arr-oom", limits.clone());
        let err = vm_arr
            .eval(
                "let keep = []; for (let i = 0; i < 8; i++) { let buf = new Uint8Array(8192); keep.push(() => buf); }",
            )
            .expect_err("captured closure array retention must exceed memory limit");
        assert!(
            matches!(err, QuickJsError::MemoryLimitExceeded { .. }),
            "unexpected error for array closure retention: {err:?}"
        );

        // Capturing a block-scoped Uint8Array in closures retained via ctx.onDispose must hit the limit.
        let mut vm_dispose = LightweightJsVm::new("closure-dispose-oom", limits);
        let err = vm_dispose
            .eval(
                "for (let i = 0; i < 8; i++) { let buf = new Uint8Array(8192); ctx.onDispose(() => buf); }",
            )
            .expect_err("captured closure onDispose retention must exceed memory limit");
        assert!(
            matches!(err, QuickJsError::MemoryLimitExceeded { .. }),
            "unexpected error for onDispose closure retention: {err:?}"
        );
    }

    #[test]
    fn reassigning_captured_closure_var_preserves_memory_accounting() {
        let limits = QuickJsResourceLimits {
            memory_limit_bytes: 32 * 1024,
            ..QuickJsResourceLimits::default()
        };
        let mut vm = LightweightJsVm::new("capture-reassign-test", limits);
        vm.eval(
            "let keep = null; { let buf = new Uint8Array(8192); keep = () => { buf = 0; return buf; }; }",
        )
        .expect("define closure with captured Uint8Array");
        let before = vm.memory_usage_bytes();
        assert!(before >= 8192, "closure capture should be accounted for: {before}");

        // Reassigning the captured variable inside the closure must not underflow
        // or drop the accounted usage of `keep`.
        assert!(matches!(
            vm.eval("keep()").expect("invoke closure"),
            JsValue::Number(n) if n == 0.0
        ));
        let after = vm.memory_usage_bytes();
        assert_eq!(after, before, "memory usage must remain balanced across closure invocation");

        // Subsequent allocations still enforce memory_limit_bytes.
        let err = vm
            .eval("let extra = new Uint8Array(28000);")
            .expect_err("allocation exceeding limit after closure call must fail");
        assert!(
            matches!(err, QuickJsError::MemoryLimitExceeded { .. }),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn transient_array_and_object_literal_cloning_enforces_memory_limit() {
        let limits = QuickJsResourceLimits {
            memory_limit_bytes: 32 * 1024,
            ..QuickJsResourceLimits::default()
        };
        let mut vm = LightweightJsVm::new("literal-peak-test", limits);
        vm.eval("let a = new Uint8Array(8192);")
            .expect("allocate base buffer");

        let err = vm
            .eval("[a, a, a, a, a]")
            .expect_err("array literal exceeding memory limit must fail");
        assert!(
            matches!(err, QuickJsError::MemoryLimitExceeded { .. }),
            "unexpected error for array literal: {err:?}"
        );

        let err = vm
            .eval("let o = { k1: a, k2: a, k3: a, k4: a, k5: a };")
            .expect_err("object literal exceeding memory limit must fail");
        assert!(
            matches!(err, QuickJsError::MemoryLimitExceeded { .. }),
            "unexpected error for object literal: {err:?}"
        );

        // Transient charges must be released on error so small subsequent evals succeed.
        assert!(matches!(
            vm.eval("1 + 2").expect("subsequent eval succeeds"),
            JsValue::Number(n) if (n - 3.0).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn object_property_insertion_and_scope_exit_preserve_memory_accounting() {
        let limits = QuickJsResourceLimits {
            memory_limit_bytes: 32 * 1024,
            ..QuickJsResourceLimits::default()
        };
        let mut vm = LightweightJsVm::new("obj-prop-accounting-test", limits);
        vm.eval("let anchor = new Uint8Array(16384);")
            .expect("allocate anchor");
        let before = vm.memory_usage_bytes();

        // Repeatedly insert properties via member and index assignment inside a block scope.
        // Without the 32-byte per-entry charge, scope exit would subtract 32 bytes/entry
        // and underflow `anchor`'s accounted memory.
        vm.eval(
            "{ let o = {}; for (let i = 0; i < 64; i++) { o[i] = i; } o.extra = 1; }",
        )
        .expect("block with object property insertions");
        let after = vm.memory_usage_bytes();
        assert_eq!(
            after, before,
            "object property insertion + scope exit must not underflow MemoryTracker"
        );

        // Memory limit must still be enforced on subsequent allocations.
        let err = vm
            .eval("let over = new Uint8Array(20000);")
            .expect_err("allocation exceeding limit must fail");
        assert!(
            matches!(err, QuickJsError::MemoryLimitExceeded { .. }),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn repeated_large_call_arguments_enforce_memory_limit() {
        let limits = QuickJsResourceLimits {
            memory_limit_bytes: 32 * 1024,
            ..QuickJsResourceLimits::default()
        };
        let mut vm = LightweightJsVm::new("call-args-peak-test", limits);
        vm.eval("function noop(a, b, c, d, e) { return 1; } let buf = new Uint8Array(8192);")
            .expect("setup function and buffer");

        let err = vm
            .eval("noop(buf, buf, buf, buf, buf)")
            .expect_err("passing repeated large arguments must exceed memory limit");
        assert!(
            matches!(err, QuickJsError::MemoryLimitExceeded { .. }),
            "unexpected error: {err:?}"
        );

        // Transient argument charges must be released on error.
        assert!(matches!(
            vm.eval("noop(1, 2, 3, 4, 5)").expect("small call succeeds"),
            JsValue::Number(n) if (n - 1.0).abs() < f64::EPSILON
        ));
    }
}
