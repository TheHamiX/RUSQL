//! SQLite-style JSON scalar functions, with a small RFC-8259/JSON5 parser,
//! JSON path editing and SQLite JSONB interchange.

#[path = "jsonb.rs"]
mod binary;
#[path = "json_table.rs"]
pub(crate) mod table;

use crate::ast::Expr;
use crate::error::{Error, Result};
use crate::eval::{eval_expr_bound, Scope};
use crate::params::Bindings;
use crate::value::Value;

// Read compatibility with the original, text-backed JSONB envelope.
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

const MAX_DEPTH: usize = 1000;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    // JSON numbers can exceed SQL's integer range and decimal precision.
    // Retain their validated spelling until conversion to a SQL scalar.
    IntegerText(String),
    DecimalText(String),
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

    fn parse_scalar(&mut self) -> std::result::Result<Json, ParseError> {
        match self.peek() {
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
                    if negative && value == 1u64 << 63 {
                        return Ok(Json::Int(i64::MIN));
                    }
                    let sign = if negative { "-" } else { "" };
                    return Ok(Json::IntegerText(format!("{sign}{value}")));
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
        if integer_digits > 1 && first_digit == Some('0') {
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
            if self.pos == start && (!self.json5 || integer_digits == 0) {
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
        let text = self.input[start..self.pos].trim_start_matches('+');
        if !real {
            if text != "-0" {
                if let Ok(value) = text.parse::<i64>() {
                    return Ok(Json::Int(value));
                }
            }
            return Ok(Json::IntegerText(text.to_owned()));
        }
        let mut text = text.to_owned();
        if self.json5 {
            let sign = usize::from(negative);
            if text.as_bytes()[sign] == b'.' {
                text.insert(sign, '0');
            }
            let exponent = text.find(['e', 'E']).unwrap_or(text.len());
            if text.as_bytes()[exponent - 1] == b'.' {
                text.insert(exponent, '0');
            }
        }
        Ok(Json::DecimalText(text))
    }

    fn parse_string(&mut self) -> std::result::Result<String, ParseError> {
        let quote = self.bump().ok_or_else(|| ParseError {
            position: self.input[..self.pos].chars().count() + 1,
        })?;
        self.string_body(Some(quote))
    }

    // SQLite TEXTJ and TEXT5 payloads store the escaped body without delimiters.
    fn string_body(&mut self, quote: Option<char>) -> std::result::Result<String, ParseError> {
        let mut out = String::new();
        loop {
            if quote.is_none() && self.pos == self.input.len() {
                return Ok(out);
            }
            let ch = self.bump().ok_or_else(|| ParseError {
                position: self.input[..self.pos].chars().count() + 1,
            })?;
            if quote.is_none() && ch == '"' && !self.json5 {
                return self.error();
            }
            if Some(ch) == quote {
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
                if ch < '\u{20}' && !(quote.is_none() && self.json5) {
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

    fn object_label(&mut self) -> std::result::Result<String, ParseError> {
        let key = self.parse_key()?;
        self.skip_ws()?;
        if self.bump() != Some(':') {
            return self.error();
        }
        Ok(key)
    }

    // An explicit stack keeps the documented depth independent of the
    // platform's thread stack. Count empty containers toward the limit too.
    fn parse_value(&mut self, max_depth: usize) -> std::result::Result<Json, ParseError> {
        enum Frame {
            Array(Vec<Json>),
            Object(Vec<(String, Json)>, String),
        }
        let mut stack = Vec::new();
        loop {
            self.skip_ws()?;
            let mut value = if let Some(open @ ('[' | '{')) = self.peek() {
                if stack.len() >= max_depth {
                    return self.error();
                }
                self.bump();
                self.skip_ws()?;
                let array = open == '[';
                if self.peek() == Some(if array { ']' } else { '}' }) {
                    self.bump();
                    if array {
                        Json::Array(Vec::new())
                    } else {
                        Json::Object(Vec::new())
                    }
                } else {
                    stack.push(if array {
                        Frame::Array(Vec::new())
                    } else {
                        Frame::Object(Vec::new(), self.object_label()?)
                    });
                    continue;
                }
            } else {
                self.parse_scalar()?
            };
            loop {
                let Some(parent) = stack.last_mut() else {
                    return Ok(value);
                };
                let close = match parent {
                    Frame::Array(items) => {
                        items.push(value);
                        ']'
                    }
                    Frame::Object(entries, key) => {
                        entries.push((std::mem::take(key), value));
                        '}'
                    }
                };
                self.skip_ws()?;
                if self.peek() == Some(',') {
                    self.bump();
                    self.skip_ws()?;
                    if !self.json5 || self.peek() != Some(close) {
                        if let Frame::Object(_, key) = parent {
                            *key = self.object_label()?;
                        }
                        break;
                    }
                }
                if self.bump() != Some(close) {
                    return self.error();
                }
                value = match stack.pop().unwrap() {
                    Frame::Array(items) => Json::Array(items),
                    Frame::Object(entries, _) => Json::Object(entries),
                };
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

fn parse_json_text(input: &str, json5: bool) -> std::result::Result<Json, ParseError> {
    parse_text(input, json5, MAX_DEPTH)
}

/// Protocol messages have a much smaller depth ceiling than SQL documents.
pub(crate) fn parse_message(input: &str) -> Option<Json> {
    parse_text(input, false, 32).ok()
}

fn parse_text(input: &str, json5: bool, max_depth: usize) -> std::result::Result<Json, ParseError> {
    let mut parser = Parser::new(input, json5);
    let value = parser.parse_value(max_depth)?;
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
        if steps.len() >= MAX_DEPTH {
            return Err(());
        }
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
                    // A quoted empty key is a valid object member, e.g. $."".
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

// A valid input can become too deep when it is embedded into another
// document. Keep only one cursor per parent, even for very wide arrays.
fn check_depth(mut node: &Json, parents: usize) -> Result<()> {
    let mut stack = Vec::new();
    let mut index = 0;
    loop {
        if index == 0
            && parents + stack.len() >= MAX_DEPTH
            && matches!(node, Json::Object(_) | Json::Array(_))
        {
            return Err(Error::new("JSON depth limit exceeded"));
        }
        let child = match node {
            Json::Array(a) => a.get(index),
            Json::Object(o) => o.get(index).map(|entry| &entry.1),
            _ => None,
        };
        if let Some(child) = child {
            stack.push((node, index + 1));
            node = child;
            index = 0;
        } else if let Some(parent) = stack.pop() {
            (node, index) = parent;
        } else {
            return Ok(());
        }
    }
}

pub(crate) fn render_compact(json: &Json) -> String {
    let mut out = String::new();
    write_compact(json, &mut out);
    out
}

fn write_compact(json: &Json, out: &mut String) {
    match json {
        Json::Null => out.push_str("null"),
        Json::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Json::Int(value) => out.push_str(&value.to_string()),
        Json::IntegerText(text) | Json::DecimalText(text) => out.push_str(text),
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
    let mut bytes = Vec::new();
    binary::write(&mut bytes, json);
    bytes
}

fn jsonb_result(bytes: &[u8]) -> std::result::Result<Json, usize> {
    if let Some(text) = bytes.strip_prefix(JSONB_MAGIC) {
        let text = std::str::from_utf8(text).map_err(|_| 1usize)?;
        return parse_json_text(text, false).map_err(|e| e.position);
    }
    binary::decode(bytes)
}

fn jsonb_decode(bytes: &[u8]) -> Option<Json> {
    jsonb_result(bytes).ok()
}

fn looks_jsonb(bytes: &[u8]) -> bool {
    bytes.starts_with(JSONB_MAGIC) || binary::looks_like(bytes)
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
        Value::Blob(bytes) => {
            jsonb_decode(&bytes).ok_or_else(|| Error::new("JSON cannot hold BLOB values"))
        }
    }
}

fn sql_value(json: &Json) -> Value {
    match json {
        Json::Null => Value::Null,
        Json::Bool(value) => Value::Integer(if *value { 1 } else { 0 }),
        Json::Int(value) => Value::Integer(*value),
        Json::IntegerText(text) if text == "-0" => Value::Integer(0),
        Json::IntegerText(text) | Json::DecimalText(text) => {
            Value::Real(text.parse().expect("validated JSON number"))
        }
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
        Json::Int(_) | Json::IntegerText(_) => "integer",
        Json::Real(_) | Json::DecimalText(_) => "real",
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
            check_depth(&json, 0)?;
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
            check_depth(&json, 0)?;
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
                Value::Blob(bytes) => jsonb_result(&bytes).err().unwrap_or(0) as i64,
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
            if args.len() == 2 {
                let Some(path) = path_arg(&args[1], scope, group, bindings)? else {
                    return Ok(Value::Null);
                };
                return Ok(match get(&doc, &path) {
                    None => Value::Null,
                    Some(json @ (Json::Array(_) | Json::Object(_))) if blob => {
                        Value::Blob(jsonb_encode(json))
                    }
                    Some(json) => sql_value(json),
                });
            }
            let mut out = GroupBuffer::new(false, blob);
            for arg in &args[1..] {
                let Some(path) = path_arg(arg, scope, group, bindings)? else {
                    return Ok(Value::Null);
                };
                let size = out.push(None, get(&doc, &path).unwrap_or(&Json::Null))?;
                bindings
                    .execution_limits()
                    .charge_bytes(&mut 0, size, "JSON extraction")?;
            }
            Ok(out.close(false))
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
                check_depth(&value, path.len())?;
                edit(&mut doc, &path, value, mode);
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

// Construct missing ancestors from the inside out. An out-of-range step
// discards the whole addition, leaving the existing document untouched.
fn new_branch(path: &[PathStep], mut value: Json) -> Option<Json> {
    for step in path.iter().rev() {
        value = match step {
            PathStep::Key(key) => Json::Object(vec![(key.clone(), value)]),
            PathStep::Index(PathIndex::At(0) | PathIndex::Append | PathIndex::FromEnd(0)) => {
                Json::Array(vec![value])
            }
            PathStep::Index(_) => return None,
        };
    }
    Some(value)
}

fn edit(mut node: &mut Json, path: &[PathStep], value: Json, mode: EditMode) {
    for (i, step) in path.iter().enumerate() {
        let tail = &path[i + 1..];
        node = match (step, node) {
            (PathStep::Key(key), Json::Object(entries)) => {
                if let Some(pos) = entries.iter().position(|(k, _)| k == key) {
                    &mut entries[pos].1
                } else {
                    if mode != EditMode::Replace {
                        if let Some(branch) = new_branch(tail, value) {
                            entries.push((key.clone(), branch));
                        }
                    }
                    return;
                }
            }
            (PathStep::Index(index), Json::Array(items)) => {
                let pos = match index {
                    PathIndex::Append => items.len(),
                    PathIndex::At(pos) => *pos,
                    PathIndex::FromEnd(back) => {
                        let Some(pos) = items.len().checked_sub(*back) else {
                            return;
                        };
                        pos
                    }
                };
                if pos > items.len() {
                    return;
                }
                if mode == EditMode::ArrayInsert && tail.is_empty() {
                    items.insert(pos, value);
                    return;
                }
                if pos == items.len() {
                    if mode != EditMode::Replace {
                        if let Some(branch) = new_branch(tail, value) {
                            items.push(branch);
                        }
                    }
                    return;
                }
                &mut items[pos]
            }
            _ => return,
        };
    }
    if matches!(mode, EditMode::Set | EditMode::Replace) {
        *node = value;
    }
}

fn remove(mut node: Json, path: &[PathStep]) -> Option<Json> {
    if path.is_empty() {
        return None;
    }
    let mut current = &mut node;
    for (i, step) in path.iter().enumerate() {
        let last = i + 1 == path.len();
        current = match (step, current) {
            (PathStep::Key(key), Json::Object(entries)) => {
                let Some(pos) = entries.iter().position(|(k, _)| k == key) else {
                    break;
                };
                if last {
                    entries.remove(pos);
                    break;
                }
                &mut entries[pos].1
            }
            (PathStep::Index(index), Json::Array(items)) => {
                let Some(pos) = resolve_index(*index, items.len()) else {
                    break;
                };
                if last {
                    items.remove(pos);
                    break;
                }
                &mut items[pos]
            }
            _ => break,
        };
    }
    Some(node)
}

fn merge_patch(target: Json, patch: Json) -> Json {
    struct Parent {
        entries: Vec<(String, Json)>,
        pending: std::vec::IntoIter<(String, Json)>,
        index: usize,
    }
    fn parent(target: Json, changes: Vec<(String, Json)>) -> Parent {
        let entries = match target {
            Json::Object(entries) => entries,
            _ => Vec::new(),
        };
        Parent {
            entries,
            pending: changes.into_iter(),
            index: 0,
        }
    }
    let Json::Object(changes) = patch else {
        return patch;
    };
    let mut stack = vec![parent(target, changes)];
    loop {
        let current = stack.last_mut().unwrap();
        if let Some((key, value)) = current.pending.next() {
            if value == Json::Null {
                current.entries.retain(|(name, _)| name != &key);
                continue;
            }
            let index = current
                .entries
                .iter()
                .position(|(k, _)| k == &key)
                .unwrap_or_else(|| {
                    current.entries.push((key, Json::Null));
                    current.entries.len() - 1
                });
            let slot = &mut current.entries[index].1;
            if let Json::Object(changes) = value {
                current.index = index;
                let old = std::mem::replace(slot, Json::Null);
                stack.push(parent(old, changes));
            } else {
                *slot = value;
            }
        } else {
            let done = Json::Object(stack.pop().unwrap().entries);
            let Some(current) = stack.last_mut() else {
                return done;
            };
            current.entries[current.index].1 = done;
        }
    }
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
    out: GroupBuffer,
}
#[derive(Clone)]
enum GroupBuffer {
    Text(String),
    Binary(Vec<u8>),
}
impl<'a> JsonGroup<'a> {
    pub(crate) fn new(name: &str, args: &'a [Expr], b: &Bindings<'_>) -> Result<Self> {
        let object = name.ends_with("_object");
        let binary = name.starts_with("jsonb_");
        b.execution_limits()
            .charge_bytes(&mut 0, if binary { 1 } else { 2 }, "JSON aggregate")?;
        let out = GroupBuffer::new(object, binary);
        Ok(Self {
            expr: &args[usize::from(object)],
            object,
            out,
        })
    }
    pub(crate) fn add(&mut self, args: &[Value], b: &Bindings<'_>) -> Result<()> {
        use std::borrow::Cow;
        let label = if self.object {
            Some(match &args[0] {
                Value::Null => return Ok(()),
                Value::Text(key) => Cow::Borrowed(key.as_str()),
                Value::Blob(bytes) => Cow::Borrowed(
                    std::str::from_utf8(bytes)
                        .map_err(|_| Error::new("invalid UTF-8 in JSON label"))?,
                ),
                other => Cow::Owned(other.to_text()),
            })
        } else {
            None
        };
        let item = nested_value(self.expr, args[usize::from(self.object)].clone())?;
        let size = self.out.push(label.as_deref(), &item)?;
        b.execution_limits()
            .charge_bytes(&mut 0, size, "JSON aggregate")
    }
    pub(crate) fn value(&self) -> Value {
        self.out.clone().close(self.object)
    }
    pub(crate) fn finish(self) -> Value {
        self.out.close(self.object)
    }
}

impl GroupBuffer {
    fn new(object: bool, binary: bool) -> Self {
        if binary {
            GroupBuffer::Binary(vec![0])
        } else {
            GroupBuffer::Text(String::from(if object { '{' } else { '[' }))
        }
    }
    fn push(&mut self, label: Option<&str>, item: &Json) -> Result<usize> {
        check_depth(item, 1)?;
        let size = match self {
            GroupBuffer::Text(out) => {
                if out.len() > 1 {
                    out.push(',');
                }
                if let Some(key) = label {
                    write_string(key, out);
                    out.push(':');
                }
                write_compact(item, out);
                out.len().saturating_add(1)
            }
            GroupBuffer::Binary(out) => {
                if let Some(key) = label {
                    binary::put_text(out, key);
                }
                binary::write(out, item);
                let payload = out.len() - 1;
                payload.saturating_add(binary::header_len(payload))
            }
        };
        Ok(size)
    }
    fn close(self, object: bool) -> Value {
        match self {
            GroupBuffer::Text(mut out) => {
                out.push(if object { '}' } else { ']' });
                Value::Text(out)
            }
            GroupBuffer::Binary(mut out) => {
                binary::close(&mut out, 0, object);
                Value::Blob(out)
            }
        }
    }
}
