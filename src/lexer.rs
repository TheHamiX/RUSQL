//! Hand written tokenizer.

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sym {
    Eq,
    Neq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Concat,
    JsonArrow,
    JsonArrowText,
    Amp,
    Pipe,
    Tilde,
    Shl,
    Shr,
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Word(String),
    QuotedIdent(String),
    Int(i64),
    /// Magnitude 2^63, only valid immediately after unary minus.
    MinIntegerMagnitude,
    Real(f64),
    Str(String),
    Blob(Vec<u8>),
    Parameter(String),
    Symbol(Sym),
    Eof,
}

pub fn sym_str(s: Sym) -> &'static str {
    match s {
        Sym::Eq => "=",
        Sym::Neq => "<>",
        Sym::Lt => "<",
        Sym::LtEq => "<=",
        Sym::Gt => ">",
        Sym::GtEq => ">=",
        Sym::Plus => "+",
        Sym::Minus => "-",
        Sym::Star => "*",
        Sym::Slash => "/",
        Sym::Percent => "%",
        Sym::Concat => "||",
        Sym::JsonArrow => "->",
        Sym::JsonArrowText => "->>",
        Sym::Amp => "&",
        Sym::Pipe => "|",
        Sym::Tilde => "~",
        Sym::Shl => "<<",
        Sym::Shr => ">>",
        Sym::LParen => "(",
        Sym::RParen => ")",
        Sym::Comma => ",",
        Sym::Semicolon => ";",
        Sym::Dot => ".",
    }
}

pub fn tokenize(input: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut tokens = Vec::new();

    while i < n {
        let c = chars[i];

        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // -- line comment
        if c == '-' && i + 1 < n && chars[i + 1] == '-' {
            i += 2;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        // /* block comment */
        if c == '/' && i + 1 < n && chars[i + 1] == '*' {
            i += 2;
            let mut depth = 1;
            while i < n && depth > 0 {
                if i + 1 < n && chars[i] == '/' && chars[i + 1] == '*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < n && chars[i] == '*' && chars[i + 1] == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return Err(Error::new("unterminated block comment"));
            }
            continue;
        }
        if matches!(c, '?' | ':' | '@' | '$') {
            let start = i;
            i += 1;
            if c == '?' {
                while i < n && chars[i].is_ascii_digit() {
                    i += 1;
                }
            } else {
                if i == n || !(chars[i].is_alphabetic() || chars[i] == '_') {
                    return Err(Error::new("parameter name requires an identifier"));
                }
                while i < n && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                    i += 1;
                }
            }
            tokens.push(Token::Parameter(chars[start..i].iter().collect()));
            continue;
        }
        // A binary prefix must be directly adjacent to its quote.
        if matches!(c, 'x' | 'X') && i + 1 < n && chars[i + 1] == '\'' {
            i += 2;
            let start = i;
            while i < n && chars[i] != '\'' {
                i += 1;
            }
            if i == n {
                return Err(Error::new("unterminated BLOB literal"));
            }
            let hex: String = chars[start..i].iter().collect();
            tokens.push(Token::Blob(crate::value::decode_hex(&hex)?));
            i += 1;
            continue;
        }
        // string literal
        if c == '\'' {
            i += 1;
            let mut s = String::new();
            loop {
                if i >= n {
                    return Err(Error::new("unterminated string literal"));
                }
                let ch = chars[i];
                if ch == '\'' {
                    if i + 1 < n && chars[i + 1] == '\'' {
                        s.push('\'');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    s.push(ch);
                    i += 1;
                }
            }
            tokens.push(Token::Str(s));
            continue;
        }
        // quoted identifier
        if c == '"' || c == '`' {
            let quote = c;
            i += 1;
            let mut s = String::new();
            loop {
                if i >= n {
                    return Err(Error::new("unterminated quoted identifier"));
                }
                let ch = chars[i];
                if ch == quote {
                    if i + 1 < n && chars[i + 1] == quote {
                        s.push(quote);
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    s.push(ch);
                    i += 1;
                }
            }
            if s.is_empty() {
                return Err(Error::new("an identifier cannot be empty"));
            }
            tokens.push(Token::QuotedIdent(s));
            continue;
        }
        // number
        if c.is_ascii_digit() || (c == '.' && i + 1 < n && chars[i + 1].is_ascii_digit()) {
            let start = i;
            let mut has_dot = false;
            let mut has_exp = false;
            if c == '.' {
                has_dot = true;
                i += 1;
            }
            while i < n && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i < n && chars[i] == '.' && !has_dot {
                has_dot = true;
                i += 1;
                while i < n && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < n && (chars[i] == 'e' || chars[i] == 'E') {
                let mut j = i + 1;
                if j < n && (chars[j] == '+' || chars[j] == '-') {
                    j += 1;
                }
                if j < n && chars[j].is_ascii_digit() {
                    has_exp = true;
                    i = j;
                    while i < n && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                } else {
                    return Err(Error::new("an exponent must contain digits"));
                }
            }
            let text: String = chars[start..i].iter().collect();
            if has_dot || has_exp {
                let f: f64 = text
                    .parse()
                    .map_err(|_| Error::new(format!("invalid number: {text}")))?;
                if !f.is_finite() {
                    return Err(Error::new(format!("real number out of range: {text}")));
                }
                tokens.push(Token::Real(f));
            } else {
                match text.parse::<i64>() {
                    Ok(v) => tokens.push(Token::Int(v)),
                    Err(_) if text.parse::<u64>() == Ok(1u64 << 63) => {
                        tokens.push(Token::MinIntegerMagnitude);
                    }
                    Err(_) => return Err(Error::new(format!("integer out of range: {text}"))),
                }
            }
            continue;
        }
        // word / identifier / keyword
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < n && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                i += 1;
            }
            let w: String = chars[start..i].iter().collect();
            tokens.push(Token::Word(w));
            continue;
        }
        // symbols
        let sym = match c {
            '=' => {
                i += 1;
                Sym::Eq
            }
            '!' => {
                if i + 1 < n && chars[i + 1] == '=' {
                    i += 2;
                    Sym::Neq
                } else {
                    return Err(Error::new("unexpected '!'"));
                }
            }
            '<' => {
                if i + 1 < n && chars[i + 1] == '=' {
                    i += 2;
                    Sym::LtEq
                } else if i + 1 < n && chars[i + 1] == '>' {
                    i += 2;
                    Sym::Neq
                } else if i + 1 < n && chars[i + 1] == '<' {
                    i += 2;
                    Sym::Shl
                } else {
                    i += 1;
                    Sym::Lt
                }
            }
            '>' => {
                if i + 1 < n && chars[i + 1] == '=' {
                    i += 2;
                    Sym::GtEq
                } else if i + 1 < n && chars[i + 1] == '>' {
                    i += 2;
                    Sym::Shr
                } else {
                    i += 1;
                    Sym::Gt
                }
            }
            '+' => {
                i += 1;
                Sym::Plus
            }
            '-' => {
                i += 1;
                if chars.get(i) != Some(&'>') {
                    Sym::Minus
                } else {
                    i += 1;
                    if chars.get(i) == Some(&'>') {
                        i += 1;
                        Sym::JsonArrowText
                    } else {
                        Sym::JsonArrow
                    }
                }
            }
            '*' => {
                i += 1;
                Sym::Star
            }
            '/' => {
                i += 1;
                Sym::Slash
            }
            '%' => {
                i += 1;
                Sym::Percent
            }
            '|' => {
                if i + 1 < n && chars[i + 1] == '|' {
                    i += 2;
                    Sym::Concat
                } else {
                    i += 1;
                    Sym::Pipe
                }
            }
            '&' => {
                i += 1;
                Sym::Amp
            }
            '~' => {
                i += 1;
                Sym::Tilde
            }
            '(' => {
                i += 1;
                Sym::LParen
            }
            ')' => {
                i += 1;
                Sym::RParen
            }
            ',' => {
                i += 1;
                Sym::Comma
            }
            ';' => {
                i += 1;
                Sym::Semicolon
            }
            '.' => {
                i += 1;
                Sym::Dot
            }
            other => return Err(Error::new(format!("unexpected character '{other}'"))),
        };
        tokens.push(Token::Symbol(sym));
    }

    tokens.push(Token::Eof);
    Ok(tokens)
}
