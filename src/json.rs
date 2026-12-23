//! SQLite-style JSON scalar functions, with a small RFC-8259/JSON5 parser,
//! JSON path editing and a private JSONB envelope for the `jsonb_*` family.

use crate::ast::Expr;
use crate::error::{Error, Result};
use crate::eval::{eval_expr_bound, Scope};
use crate::params::Bindings;
use crate::value::Value;

const JSONB_MAGIC: &[u8] = b"$RUSQL-JSONB-1$";

pub(crate) fn is_json_function(name: &str) -> bool {
    matches!(
        name,
        "json"
            | "jsonb"
            | "json_array"
            | "jsonb_array"
            | "json_array_length"
            | "json_error_position"
            | "json_extract"
            | "jsonb_extract"
            | "json_insert"
            | "jsonb_insert"
            | "json_object"
            | "jsonb_object"
            | "json_patch"
            | "jsonb_patch"
            | "json_pretty"
            | "json_quote"
            | "json_remove"
            | "jsonb_remove"
            | "json_replace"
            | "jsonb_replace"
            | "json_set"
            | "jsonb_set"
            | "json_array_insert"
            | "jsonb_array_insert"
            | "json_type"
            | "json_valid"
    )
}

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

#[derive(Debug, Clone)]
enum PathStep {
    Key(String),
    Index(PathIndex),
}

#[derive(Debug, Clone, Copy)]
enum PathIndex {
    At(usize),
    FromEnd(usize),
    Append,
}

#[derive(Debug, Clone, Copy)]
struct ParseError {
    position: usize,
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    json5: bool,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str, json5: bool) -> Self {
        Self {
            input,
            pos: 0,
            json5,
        }
    }

    fn error<T>(&self) -> std::result::Result<T, ParseError> {
        Err(ParseError {
            position: self.input[..self.pos].chars().count() + 1,
        })
    }

    fn peek(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) -> std::result::Result<(), ParseError> {
        loop {
            match self.peek() {
                Some(ch)
                    if if self.json5 {
                        ch.is_whitespace()
                    } else {
                        matches!(ch, ' ' | '\t' | '\n' | '\r')
                    } =>
                {
                    self.bump();
                }
                Some('/') if self.json5 => {
                    self.bump();
                    match self.peek() {
                        Some('/') => {
                            self.bump();
                            while let Some(ch) = self.peek() {
                                self.bump();
                                if ch == '\n' {
                                    break;
                                }
                            }
                        }
                        Some('*') => {
                            self.bump();
                            let mut closed = false;
                            while let Some(ch) = self.bump() {
                                if ch == '*' && self.peek() == Some('/') {
                                    self.bump();
                                    closed = true;
                                    break;
                                }
                            }
                            if !closed {
                                return self.error();
                            }
                        }
                        _ => return self.error(),
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> std::result::Result<Json, ParseError> {
        if depth > 1000 {
            return self.error();
        }
        self.skip_ws()?;
        match self.peek() {
            Some('{') => self.parse_object(depth + 1),
            Some('[') => self.parse_array(depth + 1),
            Some('"') => Ok(Json::String(self.parse_string()?)),
            Some('\'') if self.json5 => Ok(Json::String(self.parse_string()?)),
            Some('t') => {
                self.expect_word("true")?;
                Ok(Json::Bool(true))
            }
            Some('f') => {
                self.expect_word("false")?;
                Ok(Json::Bool(false))
            }
            Some('n') => {
                let rest = &self.input[self.pos..];
                if rest.starts_with("null") {
                    self.expect_word("null")?;
                    Ok(Json::Null)
                } else if self.json5 {
                    self.parse_nan(false)
                } else {
                    self.error()
                }
            }
            Some('N') if self.json5 => self.parse_nan(false),
            Some('-' | '+' | '0'..='9' | '.') => self.parse_number(),
            Some('I' | 'i') if self.json5 => self.parse_infinity(false),
            Some('Q' | 'q' | 'S' | 's') if self.json5 => self.parse_nan(false),
            _ => self.error(),
        }
    }

    fn expect_word(&mut self, word: &str) -> std::result::Result<(), ParseError> {
        if self.input[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(())
        } else {
            self.error()
        }
    }

    fn parse_infinity(&mut self, negative: bool) -> std::result::Result<Json, ParseError> {
        let rest = &self.input[self.pos..];
        let length = if rest.len() >= 8 && rest.as_bytes()[..8].eq_ignore_ascii_case(b"infinity") {
            8
        } else if rest.len() >= 3 && rest.as_bytes()[..3].eq_ignore_ascii_case(b"inf") {
            3
        } else {
            return self.error();
        };
        self.pos += length;
        Ok(Json::Real(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        }))
    }

    fn parse_nan(&mut self, negative: bool) -> std::result::Result<Json, ParseError> {
        let rest = &self.input[self.pos..];
        let length = if rest.len() >= 4
            && (rest.as_bytes()[..4].eq_ignore_ascii_case(b"qnan")
                || rest.as_bytes()[..4].eq_ignore_ascii_case(b"snan"))
        {
            4
        } else if rest.len() >= 3 && rest.as_bytes()[..3].eq_ignore_ascii_case(b"nan") {
            3
        } else {
            return self.error();
        };
        if negative {
            return self.error();
        }
        self.pos += length;
        Ok(Json::Null)
    }

    fn parse_number(&mut self) -> std::result::Result<Json, ParseError> {
        let start = self.pos;
        let negative = match self.peek() {
            Some('-') => {
                self.bump();
                true
            }
            Some('+') if self.json5 => {
                self.bump();
                false
            }
            Some('+') => return self.error(),
            _ => false,
        };
        if self.json5 {
            let rest = &self.input[self.pos..];
            if rest.starts_with("0x") || rest.starts_with("0X") {
                self.pos += 2;
                let digits_start = self.pos;
                while self.peek().is_some_and(|ch| ch.is_ascii_hexdigit()) {
                    self.bump();
                }
                if self.pos == digits_start {
                    return self.error();
                }
                let digits = &self.input[digits_start..self.pos];
                if let Ok(value) = i64::from_str_radix(digits, 16) {
                    return Ok(Json::Int(if negative { -value } else { value }));
                }
                if let Ok(value) = u64::from_str_radix(digits, 16) {
                    let value = value as f64;
                    return Ok(Json::Real(if negative { -value } else { value }));
                }
                return self.error();
            }
            let rest = &self.input[self.pos..];
            if rest.len() >= 8 && rest.as_bytes()[..8].eq_ignore_ascii_case(b"infinity") {
                self.pos += 8;
                return Ok(Json::Real(if negative {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                }));
            }
            if rest.len() >= 3 && rest.as_bytes()[..3].eq_ignore_ascii_case(b"inf") {
                self.pos += 3;
                return Ok(Json::Real(if negative {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                }));
            }
            if rest.len() >= 3 && rest.as_bytes()[..3].eq_ignore_ascii_case(b"nan") {
                if negative {
                    return self.error();
                }
                self.pos += 3;
                return Ok(Json::Null);
            }
        }

        let mut integer_digits = 0;
        let mut first_digit = None;
        while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
            if first_digit.is_none() {
                first_digit = self.peek();
            }
            self.bump();
            integer_digits += 1;
        }
        if !self.json5 && integer_digits > 1 && first_digit == Some('0') {
            return self.error();
        }
        if integer_digits == 0 && !(self.json5 && self.peek() == Some('.')) {
            return self.error();
        }
        let mut real = false;
        if self.peek() == Some('.') {
            real = true;
            self.bump();
            let start = self.pos;
            while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                self.bump();
            }
            if self.pos == start && !self.json5 {
                return self.error();
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            real = true;
            self.bump();
            if matches!(self.peek(), Some('+' | '-')) {
                self.bump();
            }
            let start = self.pos;
            while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                self.bump();
            }
            if self.pos == start {
                return self.error();
            }
        }
        let text = &self.input[start..self.pos];
        if !real {
            if let Ok(value) = text.parse::<i64>() {
                return Ok(Json::Int(value));
            }
        }
        match json_float(text, self.json5) {
            Some(value) if value.is_finite() || self.json5 => Ok(Json::Real(value)),
            _ => self.error(),
        }
    }

    fn parse_string(&mut self) -> std::result::Result<String, ParseError> {
        let quote = self.bump().ok_or_else(|| ParseError {
            position: self.input[..self.pos].chars().count() + 1,
        })?;
        let mut out = String::new();
        loop {
            let ch = self.bump().ok_or_else(|| ParseError {
                position: self.input[..self.pos].chars().count() + 1,
            })?;
            if ch == quote {
                return Ok(out);
            }
            if ch == '\\' {
                let escape = self.bump().ok_or_else(|| ParseError {
                    position: self.input[..self.pos].chars().count() + 1,
                })?;
                match escape {
                    '"' | '\\' | '/' => out.push(escape),
                    '\'' if self.json5 => out.push('\''),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'v' if self.json5 => out.push('\u{b}'),
                    '0' if self.json5 => out.push('\0'),
                    '\n' if self.json5 => {}
                    '\r' if self.json5 => {
                        if self.peek() == Some('\n') {
                            self.bump();
                        }
                    }
                    'x' if self.json5 => {
                        let value = self.take_hex(2)?;
                        out.push(char::from_u32(value).unwrap_or('\u{FFFD}'));
                    }
                    'u' => {
                        let value = self.take_hex(4)?;
                        if (0xD800..=0xDBFF).contains(&value) {
                            let save = self.pos;
                            if self.peek() == Some('\\') {
                                self.bump();
                                if self.peek() == Some('u') {
                                    self.bump();
                                    let low = self.take_hex(4)?;
                                    if (0xDC00..=0xDFFF).contains(&low) {
                                        let code =
                                            0x10000 + ((value - 0xD800) << 10) + (low - 0xDC00);
                                        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                                        continue;
                                    }
                                }
                            }
                            self.pos = save;
                            out.push('\u{FFFD}');
                        } else {
                            out.push(char::from_u32(value).unwrap_or('\u{FFFD}'));
                        }
                    }
                    _ => return self.error(),
                }
            } else {
                if ch < '\u{20}' {
                    return self.error();
                }
                out.push(ch);
            }
        }
    }

    fn take_hex(&mut self, count: usize) -> std::result::Result<u32, ParseError> {
        let mut value = 0u32;
        for _ in 0..count {
            let ch = self.bump().ok_or_else(|| ParseError {
                position: self.input[..self.pos].chars().count() + 1,
            })?;
            let digit = ch.to_digit(16).ok_or_else(|| ParseError {
                position: self.input[..self.pos].chars().count(),
            })?;
            value = value * 16 + digit;
        }
        Ok(value)
    }

    fn parse_object(&mut self, depth: usize) -> std::result::Result<Json, ParseError> {
        self.bump();
        self.skip_ws()?;
        let mut entries = Vec::new();
        if self.peek() == Some('}') {
            self.bump();
            return Ok(Json::Object(entries));
        }
        loop {
            self.skip_ws()?;
            let key = self.parse_key()?;
            self.skip_ws()?;
            if self.bump() != Some(':') {
                return self.error();
            }
            let value = self.parse_value(depth)?;
            entries.push((key, value));
            self.skip_ws()?;
            match self.bump() {
                Some(',') => {
                    self.skip_ws()?;
                    if self.peek() == Some('}') {
                        if !self.json5 {
                            return self.error();
                        }
                        self.bump();
                        return Ok(Json::Object(entries));
                    }
                }
                Some('}') => return Ok(Json::Object(entries)),
                _ => return self.error(),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> std::result::Result<Json, ParseError> {
        self.bump();
        self.skip_ws()?;
        let mut items = Vec::new();
        if self.peek() == Some(']') {
            self.bump();
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws()?;
            match self.bump() {
                Some(',') => {
                    self.skip_ws()?;
                    if self.peek() == Some(']') {
                        if !self.json5 {
                            return self.error();
                        }
                        self.bump();
                        return Ok(Json::Array(items));
                    }
                }
                Some(']') => return Ok(Json::Array(items)),
                _ => return self.error(),
            }
        }
    }

    fn parse_key(&mut self) -> std::result::Result<String, ParseError> {
        match self.peek() {
            Some('"') => self.parse_string(),
            Some('\'') if self.json5 => self.parse_string(),
            Some(ch) if self.json5 && identifier_start(ch) => {
                let start = self.pos;
                self.bump();
                while self.peek().is_some_and(identifier_continue) {
                    self.bump();
                }
                Ok(self.input[start..self.pos].to_string())
            }
            _ => self.error(),
        }
    }
}

fn identifier_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || ch == '$' || (ch as u32 > 0x7f && !ch.is_whitespace())
}

fn identifier_continue(ch: char) -> bool {
    identifier_start(ch) || ch.is_ascii_digit()
}

fn json_float(text: &str, json5: bool) -> Option<f64> {
    if !json5 {
        return text.parse::<f64>().ok();
    }
    let (sign, rest) = if let Some(rest) = text.strip_prefix('-') {
        ("-", rest)
    } else if let Some(rest) = text.strip_prefix('+') {
        ("", rest)
    } else {
        ("", text)
    };
    let mut normalized = String::from(sign);
    if rest.starts_with('.') {
        normalized.push('0');
    }
    normalized.push_str(rest);
    if normalized.ends_with('.') {
        normalized.push('0');
    }
    normalized.parse::<f64>().ok()
}

fn parse_json_text(input: &str, json5: bool) -> std::result::Result<Json, ParseError> {
    let mut parser = Parser::new(input, json5);
    let value = parser.parse_value(0)?;
    parser.skip_ws()?;
    if parser.pos != input.len() {
        return parser.error();
    }
    Ok(value)
}

fn parse_path(text: &str) -> std::result::Result<Vec<PathStep>, ()> {
    parse_path_mode(text, true)
}
fn parse_path_mode(
    text: &str,
    allow_bare_negative: bool,
) -> std::result::Result<Vec<PathStep>, ()> {
    if !text.starts_with('$') {
        return Err(());
    }
    let bytes = text.as_bytes();
    let mut index = 1;
    let mut steps = Vec::new();
    while index < bytes.len() {
        match bytes[index] {
            b'.' => {
                index += 1;
                if index >= bytes.len() {
                    return Err(());
                }
                if matches!(bytes[index], b'"' | b'\'') {
                    let quote = bytes[index];
                    index += 1;
                    let mut label = String::new();
                    loop {
                        let ch = text.get(index..).ok_or(())?.chars().next().ok_or(())?;
                        index += ch.len_utf8();
                        if ch == char::from(quote) {
                            break;
                        }
                        if ch == '\\' {
                            let escape = text.get(index..).ok_or(())?.chars().next().ok_or(())?;
                            index += escape.len_utf8();
                            match escape {
                                '"' | '\'' | '\\' | '/' => label.push(escape),
                                'b' => label.push('\u{8}'),
                                'f' => label.push('\u{c}'),
                                'n' => label.push('\n'),
                                'r' => label.push('\r'),
                                't' => label.push('\t'),
                                'u' => {
                                    let mut value = 0u32;
                                    for _ in 0..4 {
                                        let digit = text
                                            .get(index..)
                                            .ok_or(())?
                                            .chars()
                                            .next()
                                            .ok_or(())?
                                            .to_digit(16)
                                            .ok_or(())?;
                                        index += 1;
                                        value = value * 16 + digit;
                                    }
                                    label.push(char::from_u32(value).unwrap_or('\u{FFFD}'));
                                }
                                _ => label.push(escape),
                            }
                        } else {
                            label.push(ch);
                        }
                    }
                    if label.is_empty() {
                        return Err(());
                    }
                    steps.push(PathStep::Key(label));
                } else {
                    let start = index;
                    while index < bytes.len() && !matches!(bytes[index], b'.' | b'[') {
                        index += 1;
                    }
                    if start == index {
                        return Err(());
                    }
                    steps.push(PathStep::Key(text[start..index].to_string()));
                }
            }
            b'[' => {
                let close = bytes[index..]
                    .iter()
                    .position(|byte| *byte == b']')
                    .ok_or(())?
                    + index;
                let inner = &text[index + 1..close];
                // The scalar functions historically also accept [-1].
                // Arrow selectors use negative integers or the [#-1] form.
                if !allow_bare_negative && inner.starts_with('-') {
                    return Err(());
                }
                steps.push(PathStep::Index(parse_path_index(inner)?));
                index = close + 1;
            }
            _ => return Err(()),
        }
    }
    Ok(steps)
}

fn parse_path_index(text: &str) -> std::result::Result<PathIndex, ()> {
    if text == "#" {
        return Ok(PathIndex::Append);
    }
    if let Some(rest) = text.strip_prefix("#-") {
        return Ok(PathIndex::FromEnd(rest.parse().map_err(|_| ())?));
    }
    if let Some(rest) = text.strip_prefix('-') {
        return Ok(PathIndex::FromEnd(rest.parse().map_err(|_| ())?));
    }
    Ok(PathIndex::At(text.parse().map_err(|_| ())?))
}

fn render_compact(json: &Json) -> String {
    let mut out = String::new();
    write_compact(json, &mut out);
    out
}

fn write_compact(json: &Json, out: &mut String) {
    match json {
        Json::Null => out.push_str("null"),
        Json::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Json::Int(value) => out.push_str(&value.to_string()),
        Json::Real(value) => out.push_str(&real_text(*value)),
        Json::String(value) => write_string(value, out),
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_compact(item, out);
            }
            out.push(']');
        }
        Json::Object(entries) => {
            out.push('{');
            for (index, (key, value)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_compact(value, out);
            }
            out.push('}');
        }
    }
}

fn render_pretty(json: &Json, indent: &str) -> String {
    let mut out = String::new();
    write_pretty(json, indent, 0, &mut out);
    out
}

fn write_pretty(json: &Json, indent: &str, level: usize, out: &mut String) {
    match json {
        Json::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                out.push_str(&indent.repeat(level + 1));
                write_pretty(item, indent, level + 1, out);
                if index + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&indent.repeat(level));
            out.push(']');
        }
        Json::Object(entries) if !entries.is_empty() => {
            out.push_str("{\n");
            for (index, (key, value)) in entries.iter().enumerate() {
                out.push_str(&indent.repeat(level + 1));
                write_string(key, out);
                out.push_str(": ");
                write_pretty(value, indent, level + 1, out);
                if index + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&indent.repeat(level));
            out.push('}');
        }
        other => write_compact(other, out),
    }
}

fn write_string(value: &str, out: &mut String) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch < '\u{20}' => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

fn real_text(value: f64) -> String {
    if value.is_nan() {
        return "null".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "9e999" } else { "-9e999" }.to_string();
    }
    let mut text = value.to_string();
    if !text.contains('.') && !text.contains('e') && !text.contains('E') {
        text.push_str(".0");
    }
    text
}

fn jsonb_encode(json: &Json) -> Vec<u8> {
    let text = render_compact(json);
    let mut bytes = Vec::with_capacity(JSONB_MAGIC.len() + text.len());
    bytes.extend_from_slice(JSONB_MAGIC);
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

fn jsonb_decode(bytes: &[u8]) -> Option<Json> {
    let text = bytes.strip_prefix(JSONB_MAGIC)?;
    let text = std::str::from_utf8(text).ok()?;
    parse_json_text(text, false).ok()
}

fn looks_jsonb(bytes: &[u8]) -> bool {
    bytes.starts_with(JSONB_MAGIC)
}

fn json_input(value: Value) -> Result<Json> {
    match value {
        Value::Null => Ok(Json::Null),
        Value::Boolean(value) => Ok(Json::Bool(value)),
        Value::Integer(value) => Ok(Json::Int(value)),
        Value::Real(value) if value.is_nan() => Ok(Json::Null),
        Value::Real(value) => Ok(Json::Real(value)),
        Value::Text(text) => parse_json_text(&text, true).map_err(|_| Error::new("malformed JSON")),
        Value::Blob(bytes) => jsonb_decode(&bytes).ok_or_else(|| Error::new("malformed JSON")),
    }
}

fn json_value(value: Value) -> Result<Json> {
    match value {
        Value::Null => Ok(Json::Null),
        Value::Boolean(value) => Ok(Json::Bool(value)),
        Value::Integer(value) => Ok(Json::Int(value)),
        Value::Real(value) if value.is_nan() => Ok(Json::Null),
        Value::Real(value) => Ok(Json::Real(value)),
        Value::Text(text) => Ok(Json::String(text)),
        Value::Blob(_) => Err(Error::new("JSON cannot hold BLOB values")),
    }
}

fn sql_value(json: &Json) -> Value {
    match json {
        Json::Null => Value::Null,
        Json::Bool(value) => Value::Integer(if *value { 1 } else { 0 }),
        Json::Int(value) => Value::Integer(*value),
        Json::Real(value) => Value::Real(*value),
        Json::String(text) => Value::Text(text.clone()),
        Json::Array(_) | Json::Object(_) => Value::Text(render_compact(json)),
    }
}

fn json_type(json: &Json) -> &'static str {
    match json {
        Json::Null => "null",
        Json::Bool(true) => "true",
        Json::Bool(false) => "false",
        Json::Int(_) => "integer",
        Json::Real(_) => "real",
        Json::String(_) => "text",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

/// The short selector syntax is a literal member label or an array index.
/// Only full paths interpret dots and brackets inside a label.
pub(crate) fn arrow(doc: Value, selector: &Value, scalar: bool) -> Result<Value> {
    if doc.is_null() || selector.is_null() {
        return Ok(Value::Null);
    }
    let json = json_input(doc)?;
    let invalid = || Error::new("JSON path error");
    let path = match selector {
        Value::Integer(n) => {
            let Ok(index) = usize::try_from(n.unsigned_abs()) else {
                return Ok(Value::Null);
            };
            vec![PathStep::Index(if *n < 0 {
                PathIndex::FromEnd(index)
            } else {
                PathIndex::At(index)
            })]
        }
        Value::Text(text) if text.starts_with('$') => {
            parse_path_mode(text, false).map_err(|_| invalid())?
        }
        Value::Text(text) if text.starts_with('[') => {
            parse_path_mode(&format!("${text}"), false).map_err(|_| invalid())?
        }
        Value::Text(text) if text.is_empty() => return Err(invalid()),
        Value::Blob(_) => return Err(invalid()),
        other => vec![PathStep::Key(other.to_text())],
    };
    Ok(match get(&json, &path) {
        Some(value) if scalar => sql_value(value),
        Some(value) => Value::Text(render_compact(value)),
        None => Value::Null,
    })
}

fn direct_json_function(expr: &Expr) -> Option<&str> {
    if matches!(
        expr,
        Expr::Binary {
            op: crate::ast::BinaryOp::JsonArrow,
            ..
        }
    ) {
        return Some("->");
    }
    let Expr::Function { name, .. } = expr else {
        return None;
    };
    let lower = name.to_ascii_lowercase();
    let matches = is_group(&lower)
        || matches!(
            lower.as_str(),
            "json"
                | "jsonb"
                | "json_array"
                | "jsonb_array"
                | "json_array_insert"
                | "jsonb_array_insert"
                | "json_extract"
                | "jsonb_extract"
                | "json_insert"
                | "jsonb_insert"
                | "json_object"
                | "jsonb_object"
                | "json_patch"
                | "jsonb_patch"
                | "json_pretty"
                | "json_quote"
                | "json_remove"
                | "jsonb_remove"
                | "json_replace"
                | "jsonb_replace"
                | "json_set"
                | "jsonb_set"
        );
    matches.then_some(name.as_str())
}

fn eval_arg(
    expr: &Expr,
    scope: &Scope,
    group: Option<&[Scope]>,
    bindings: &Bindings<'_>,
) -> Result<Value> {
    eval_expr_bound(expr, scope, group, bindings)
}

fn doc_arg(
    expr: &Expr,
    scope: &Scope,
    group: Option<&[Scope]>,
    bindings: &Bindings<'_>,
) -> Result<Json> {
    json_input(eval_arg(expr, scope, group, bindings)?)
}

fn value_arg(
    expr: &Expr,
    scope: &Scope,
    group: Option<&[Scope]>,
    bindings: &Bindings<'_>,
) -> Result<Json> {
    nested_value(expr, eval_arg(expr, scope, group, bindings)?)
}

fn nested_value(expr: &Expr, value: Value) -> Result<Json> {
    let Some(name) = direct_json_function(expr) else {
        return json_value(value);
    };
    let name = name.to_ascii_lowercase();
    if let Value::Blob(bytes) = &value {
        if let Some(json) = jsonb_decode(bytes) {
            return Ok(json);
        }
    }
    if matches!(name.as_str(), "json_extract" | "jsonb_extract") {
        if let Value::Text(text) = &value {
            if let Ok(json) = parse_json_text(text, true) {
                if matches!(&json, Json::Array(_) | Json::Object(_)) {
                    return Ok(json);
                }
            }
        }
        return json_value(value);
    }
    if let Value::Text(text) = &value {
        return parse_json_text(text, true).map_err(|_| Error::new("malformed JSON"));
    }
    json_value(value)
}

fn path_arg(
    expr: &Expr,
    scope: &Scope,
    group: Option<&[Scope]>,
    bindings: &Bindings<'_>,
) -> Result<Option<Vec<PathStep>>> {
    match eval_arg(expr, scope, group, bindings)? {
        Value::Null => Ok(None),
        Value::Text(text) => parse_path(&text)
            .map(Some)
            .map_err(|_| Error::new("JSON path error")),
        Value::Blob(_) => Err(Error::new("JSON path error")),
        other => parse_path(&other.to_text())
            .map(Some)
            .map_err(|_| Error::new("JSON path error")),
    }
}

pub(crate) fn eval_function(
    name: &str,
    args: &[Expr],
    scope: &Scope,
    group: Option<&[Scope]>,
    bindings: &Bindings<'_>,
) -> Result<Value> {
    match name {
        "json" => {
            let doc = doc_arg(&args[0], scope, group, bindings)?;
            Ok(Value::Text(render_compact(&doc)))
        }
        "jsonb" => {
            let doc = doc_arg(&args[0], scope, group, bindings)?;
            Ok(Value::Blob(jsonb_encode(&doc)))
        }
        "json_array" | "jsonb_array" => {
            let mut items = Vec::with_capacity(args.len());
            for arg in args {
                items.push(value_arg(arg, scope, group, bindings)?);
            }
            let json = Json::Array(items);
            Ok(if name == "jsonb_array" {
                Value::Blob(jsonb_encode(&json))
            } else {
                Value::Text(render_compact(&json))
            })
        }
        "json_object" | "jsonb_object" => {
            let mut entries = Vec::with_capacity(args.len() / 2);
            for pair in args.chunks(2) {
                let label = match eval_arg(&pair[0], scope, group, bindings)? {
                    Value::Null => String::new(),
                    Value::Blob(_) => {
                        return Err(Error::new("JSON cannot hold BLOB values"));
                    }
                    other => other.to_text(),
                };
                let value = value_arg(&pair[1], scope, group, bindings)?;
                entries.push((label, value));
            }
            let json = Json::Object(entries);
            Ok(if name == "jsonb_object" {
                Value::Blob(jsonb_encode(&json))
            } else {
                Value::Text(render_compact(&json))
            })
        }
        "json_array_length" => {
            let doc = doc_arg(&args[0], scope, group, bindings)?;
            let found = if args.len() == 2 {
                let Some(path) = path_arg(&args[1], scope, group, bindings)? else {
                    return Ok(Value::Null);
                };
                match get(&doc, &path) {
                    Some(json) => json,
                    None => return Ok(Value::Null),
                }
            } else {
                &doc
            };
            Ok(Value::Integer(match found {
                Json::Array(items) => items.len() as i64,
                _ => 0,
            }))
        }
        "json_error_position" => {
            let value = eval_arg(&args[0], scope, group, bindings)?;
            Ok(Value::Integer(match value {
                Value::Null => 0,
                Value::Blob(bytes) => i64::from(jsonb_decode(&bytes).is_none()),
                Value::Text(text) => match parse_json_text(&text, true) {
                    Ok(_) => 0,
                    Err(error) => error.position as i64,
                },
                _ => 0,
            }))
        }
        "json_extract" | "jsonb_extract" => {
            let doc = doc_arg(&args[0], scope, group, bindings)?;
            let blob = name == "jsonb_extract";
            let mut found = Vec::with_capacity(args.len() - 1);
            for arg in &args[1..] {
                let Some(path) = path_arg(arg, scope, group, bindings)? else {
                    return Ok(Value::Null);
                };
                found.push(get(&doc, &path).cloned());
            }
            if found.len() == 1 {
                match found.pop().unwrap() {
                    None => Ok(Value::Null),
                    Some(json) => {
                        if blob && matches!(&json, Json::Array(_) | Json::Object(_)) {
                            Ok(Value::Blob(jsonb_encode(&json)))
                        } else {
                            Ok(sql_value(&json))
                        }
                    }
                }
            } else {
                let json = Json::Array(
                    found
                        .into_iter()
                        .map(|item| item.unwrap_or(Json::Null))
                        .collect(),
                );
                Ok(if blob {
                    Value::Blob(jsonb_encode(&json))
                } else {
                    Value::Text(render_compact(&json))
                })
            }
        }
        "json_insert" | "jsonb_insert" | "json_replace" | "jsonb_replace" | "json_set"
        | "jsonb_set" | "json_array_insert" | "jsonb_array_insert" => {
            let mut doc = doc_arg(&args[0], scope, group, bindings)?;
            let mode = match name {
                "json_insert" | "jsonb_insert" => EditMode::Insert,
                "json_replace" | "jsonb_replace" => EditMode::Replace,
                "json_array_insert" | "jsonb_array_insert" => EditMode::ArrayInsert,
                _ => EditMode::Set,
            };
            for pair in args[1..].chunks(2) {
                let Some(path) = path_arg(&pair[0], scope, group, bindings)? else {
                    return Ok(Value::Null);
                };
                if mode == EditMode::ArrayInsert && !matches!(path.last(), Some(PathStep::Index(_)))
                {
                    return Err(Error::new("JSON path error"));
                }
                let value = value_arg(&pair[1], scope, group, bindings)?;
                doc = edit(doc, &path, value, mode);
            }
            Ok(if name.starts_with("jsonb_") {
                Value::Blob(jsonb_encode(&doc))
            } else {
                Value::Text(render_compact(&doc))
            })
        }
        "json_patch" | "jsonb_patch" => {
            let target = doc_arg(&args[0], scope, group, bindings)?;
            let patch = doc_arg(&args[1], scope, group, bindings)?;
            let doc = merge_patch(target, patch);
            Ok(if name == "jsonb_patch" {
                Value::Blob(jsonb_encode(&doc))
            } else {
                Value::Text(render_compact(&doc))
            })
        }
        "json_pretty" => {
            let doc = doc_arg(&args[0], scope, group, bindings)?;
            let indent = if args.len() == 2 {
                match eval_arg(&args[1], scope, group, bindings)? {
                    Value::Null => "    ".to_string(),
                    Value::Text(text) => text,
                    other => other.to_text(),
                }
            } else {
                "    ".to_string()
            };
            Ok(Value::Text(render_pretty(&doc, &indent)))
        }
        "json_quote" => {
            let value = eval_arg(&args[0], scope, group, bindings)?;
            if direct_json_function(&args[0]).is_some() {
                if let Value::Blob(bytes) = &value {
                    if let Some(json) = jsonb_decode(bytes) {
                        return Ok(Value::Text(render_compact(&json)));
                    }
                }
                if let Value::Text(text) = &value {
                    if let Ok(json) = parse_json_text(text, true) {
                        return Ok(Value::Text(render_compact(&json)));
                    }
                }
            }
            Ok(Value::Text(render_compact(&json_value(value)?)))
        }
        "json_remove" | "jsonb_remove" => {
            let mut doc = Some(doc_arg(&args[0], scope, group, bindings)?);
            for arg in &args[1..] {
                let Some(path) = path_arg(arg, scope, group, bindings)? else {
                    return Ok(Value::Null);
                };
                if let Some(current) = doc.take() {
                    doc = remove(current, &path);
                }
            }
            match doc {
                None => Ok(Value::Null),
                Some(doc) => Ok(if name == "jsonb_remove" {
                    Value::Blob(jsonb_encode(&doc))
                } else {
                    Value::Text(render_compact(&doc))
                }),
            }
        }
        "json_type" => {
            let doc = doc_arg(&args[0], scope, group, bindings)?;
            let found = if args.len() == 2 {
                let Some(path) = path_arg(&args[1], scope, group, bindings)? else {
                    return Ok(Value::Null);
                };
                match get(&doc, &path) {
                    Some(json) => json,
                    None => return Ok(Value::Null),
                }
            } else {
                &doc
            };
            Ok(Value::Text(json_type(found).to_string()))
        }
        "json_valid" => {
            let value = eval_arg(&args[0], scope, group, bindings)?;
            let flags = if args.len() == 2 {
                let flags = eval_arg(&args[1], scope, group, bindings)?;
                if flags.is_null() {
                    return Ok(Value::Null);
                }
                let Some(flags) = integer_value(&flags) else {
                    return Err(Error::new("json_valid() flags must be an integer"));
                };
                if !(1..=15).contains(&flags) {
                    return Err(Error::new("json_valid() flags must be between 1 and 15"));
                }
                flags as u8
            } else {
                1
            };
            if value.is_null() {
                return Ok(Value::Null);
            }
            let valid = match &value {
                Value::Text(text) => {
                    (flags & 1 != 0 && parse_json_text(text, false).is_ok())
                        || (flags & 2 != 0 && parse_json_text(text, true).is_ok())
                }
                Value::Blob(bytes) => {
                    (flags & 4 != 0 && looks_jsonb(bytes))
                        || (flags & 8 != 0 && jsonb_decode(bytes).is_some())
                }
                Value::Integer(_) | Value::Real(_) | Value::Boolean(_) => {
                    flags & 1 != 0 || flags & 2 != 0
                }
                Value::Null => false,
            };
            Ok(Value::Integer(i64::from(valid)))
        }
        _ => Err(Error::new(format!("unknown JSON function: {name}"))),
    }
}

fn integer_value(value: &Value) -> Option<i64> {
    match value {
        Value::Integer(value) => Some(*value),
        Value::Boolean(value) => Some(if *value { 1 } else { 0 }),
        Value::Real(value) if value.is_finite() && value.fract() == 0.0 => Some(*value as i64),
        Value::Text(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn resolve_index(index: PathIndex, length: usize) -> Option<usize> {
    match index {
        PathIndex::At(index) => (index < length).then_some(index),
        PathIndex::FromEnd(offset) => length.checked_sub(offset).filter(|index| *index < length),
        PathIndex::Append => None,
    }
}

fn get<'a>(json: &'a Json, path: &[PathStep]) -> Option<&'a Json> {
    let mut current = json;
    for step in path {
        current = match (step, current) {
            (PathStep::Key(key), Json::Object(entries)) => {
                &entries.iter().find(|(name, _)| name == key)?.1
            }
            (PathStep::Index(index), Json::Array(items)) => {
                &items[resolve_index(*index, items.len())?]
            }
            _ => return None,
        };
    }
    Some(current)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditMode {
    Insert,
    Replace,
    Set,
    ArrayInsert,
}

fn empty_container(step: &PathStep) -> Json {
    match step {
        PathStep::Key(_) => Json::Object(Vec::new()),
        PathStep::Index(_) => Json::Array(Vec::new()),
    }
}

fn edit(node: Json, path: &[PathStep], value: Json, mode: EditMode) -> Json {
    if path.is_empty() {
        return match mode {
            EditMode::Replace | EditMode::Set => value,
            EditMode::Insert | EditMode::ArrayInsert => node,
        };
    }
    match (&path[0], node) {
        (PathStep::Key(key), Json::Object(mut entries)) => {
            if let Some(position) = entries.iter().position(|(name, _)| name == key) {
                if path.len() == 1 {
                    if mode != EditMode::Insert {
                        entries[position].1 = value;
                    }
                } else {
                    let old = entries[position].1.clone();
                    entries[position].1 = edit(old, &path[1..], value, mode);
                }
            } else if mode != EditMode::Replace {
                if path.len() == 1 {
                    entries.push((key.clone(), value));
                } else {
                    let child = empty_container(&path[1]);
                    let child = edit(child, &path[1..], value, mode);
                    entries.push((key.clone(), child));
                }
            }
            Json::Object(entries)
        }
        (PathStep::Key(_), Json::Null) if mode != EditMode::Replace => {
            edit(Json::Object(Vec::new()), path, value, mode)
        }
        (PathStep::Index(index), Json::Array(mut items)) => {
            let position = match index {
                PathIndex::Append => Some(items.len()),
                PathIndex::At(position) => Some(*position),
                PathIndex::FromEnd(offset) => items.len().checked_sub(*offset),
            };
            let Some(position) = position else {
                return Json::Array(items);
            };
            if path.len() == 1 {
                match mode {
                    EditMode::ArrayInsert => {
                        if position <= items.len() {
                            items.insert(position, value);
                        }
                    }
                    EditMode::Insert => {
                        if position == items.len() {
                            items.push(value);
                        }
                    }
                    EditMode::Set => {
                        if position < items.len() {
                            items[position] = value;
                        } else if position == items.len() {
                            items.push(value);
                        }
                    }
                    EditMode::Replace => {
                        if position < items.len() {
                            items[position] = value;
                        }
                    }
                }
            } else if position < items.len() {
                let old = items[position].clone();
                items[position] = edit(old, &path[1..], value, mode);
            } else if position == items.len() && mode != EditMode::Replace {
                let child = empty_container(&path[1]);
                let child = edit(child, &path[1..], value, mode);
                items.push(child);
            }
            Json::Array(items)
        }
        (PathStep::Index(_), Json::Null) if mode != EditMode::Replace => {
            edit(Json::Array(Vec::new()), path, value, mode)
        }
        (_, node) => node,
    }
}

fn remove(node: Json, path: &[PathStep]) -> Option<Json> {
    if path.is_empty() {
        return None;
    }
    match (&path[0], node) {
        (PathStep::Key(key), Json::Object(mut entries)) => {
            if let Some(position) = entries.iter().position(|(name, _)| name == key) {
                if path.len() == 1 {
                    entries.remove(position);
                } else {
                    let old = entries[position].1.clone();
                    match remove(old, &path[1..]) {
                        Some(new) => entries[position].1 = new,
                        None => {
                            entries.remove(position);
                        }
                    }
                }
            }
            Some(Json::Object(entries))
        }
        (PathStep::Index(index), Json::Array(mut items)) => {
            if let Some(position) = match index {
                PathIndex::Append => None,
                PathIndex::At(position) => (*position < items.len()).then_some(*position),
                PathIndex::FromEnd(offset) => items
                    .len()
                    .checked_sub(*offset)
                    .filter(|p| *p < items.len()),
            } {
                if path.len() == 1 {
                    items.remove(position);
                } else {
                    let old = items[position].clone();
                    match remove(old, &path[1..]) {
                        Some(new) => items[position] = new,
                        None => {
                            items.remove(position);
                        }
                    }
                }
            }
            Some(Json::Array(items))
        }
        (_, node) => Some(node),
    }
}

fn merge_patch(target: Json, patch: Json) -> Json {
    let Json::Object(patch_entries) = patch else {
        return patch;
    };
    let mut entries = match target {
        Json::Object(entries) => entries,
        _ => Vec::new(),
    };
    for (key, value) in patch_entries {
        if value == Json::Null {
            entries.retain(|(name, _)| name != &key);
        } else if let Some(position) = entries.iter().position(|(name, _)| name == &key) {
            let old = entries[position].1.clone();
            entries[position].1 = merge_patch(old, value);
        } else {
            entries.push((key, merge_patch(Json::Null, value)));
        }
    }
    Json::Object(entries)
}

pub(crate) fn is_group(name: &str) -> bool {
    matches!(
        name,
        "json_group_array" | "jsonb_group_array" | "json_group_object" | "jsonb_group_object"
    )
}

/// Render incrementally. A running window may request the result repeatedly,
/// so the final delimiter is supplied only when producing a value.
pub(crate) struct JsonGroup<'a> {
    expr: &'a Expr,
    object: bool,
    binary: bool,
    used: usize,
    out: String,
    part: String,
}
impl<'a> JsonGroup<'a> {
    pub(crate) fn new(name: &str, args: &'a [Expr], b: &Bindings<'_>) -> Result<Self> {
        let object = name.ends_with("_object");
        let binary = name.starts_with("jsonb_");
        let mut used = 0;
        b.execution_limits().charge_bytes(
            &mut used,
            2 + if binary { JSONB_MAGIC.len() } else { 0 },
            "JSON aggregate",
        )?;
        let mut out = if binary {
            String::from_utf8(JSONB_MAGIC.to_vec()).unwrap()
        } else {
            String::new()
        };
        out.push(if object { '{' } else { '[' });
        Ok(Self {
            expr: &args[usize::from(object)],
            object,
            binary,
            used,
            out,
            part: String::new(),
        })
    }
    pub(crate) fn add(&mut self, args: &[Value], b: &Bindings<'_>) -> Result<()> {
        self.part.clear();
        if self.out.len() > 1 + if self.binary { JSONB_MAGIC.len() } else { 0 } {
            self.part.push(',');
        }
        if self.object {
            match &args[0] {
                Value::Null => return Ok(()),
                Value::Text(key) => write_string(key, &mut self.part),
                Value::Blob(bytes) => write_string(
                    std::str::from_utf8(bytes)
                        .map_err(|_| Error::new("invalid UTF-8 in JSON label"))?,
                    &mut self.part,
                ),
                other => write_string(&other.to_text(), &mut self.part),
            }
            self.part.push(':');
        }
        let item = nested_value(self.expr, args[usize::from(self.object)].clone())?;
        write_compact(&item, &mut self.part);
        b.execution_limits()
            .charge_bytes(&mut self.used, self.part.len(), "JSON aggregate")?;
        self.out.push_str(&self.part);
        Ok(())
    }
    fn close(mut out: String, object: bool, binary: bool) -> Value {
        out.push(if object { '}' } else { ']' });
        if binary {
            Value::Blob(out.into_bytes())
        } else {
            Value::Text(out)
        }
    }
    pub(crate) fn value(&self) -> Value {
        Self::close(self.out.clone(), self.object, self.binary)
    }
    pub(crate) fn finish(self) -> Value {
        Self::close(self.out, self.object, self.binary)
    }
}
