//! SQLite JSONB element headers and payloads. End offsets are checked against
//! the immediate container, including for non-minimal 2/3/5/9-byte headers.
//! The decoder stores open containers explicitly instead of recursing on data.
use super::{real_text, Json, Parser};

const ARRAY: u8 = 11;
const OBJECT: u8 = 12;
const TEXT: u8 = 7;
const RAW: u8 = 10;

pub(super) fn element(bytes: &[u8]) -> Option<(u8, usize, usize)> {
    let first = *bytes.first()?;
    let kind = first & 15;
    if kind > OBJECT {
        return None;
    }
    let code = first >> 4;
    let (offset, size) = if code <= 11 {
        (1, usize::from(code))
    } else {
        let width = 1usize << (code - 12);
        let mut n = [0u8; 8];
        n[8 - width..].copy_from_slice(bytes.get(1..=width)?);
        (width + 1, usize::try_from(u64::from_be_bytes(n)).ok()?)
    };
    let end = offset.checked_add(size)?;
    (end <= bytes.len() && (kind > 2 || size == 0)).then_some((kind, offset, end))
}
pub(super) fn looks_like(bytes: &[u8]) -> bool {
    element(bytes).is_some_and(|(_, _, end)| end == bytes.len())
}
fn scalar(kind: u8, bytes: &[u8]) -> Option<Json> {
    let text = std::str::from_utf8(bytes).ok()?;
    match kind {
        0 => Some(Json::Null),
        1 | 2 => Some(Json::Bool(kind == 1)),
        3..=6 => {
            if text.starts_with('+') {
                return None;
            }
            let mut parser = Parser::new(text, matches!(kind, 4 | 6));
            let value = parser.parse_number().ok()?;
            if parser.pos != text.len() {
                return None;
            }
            let hex = text
                .trim_start_matches('-')
                .get(..2)
                .is_some_and(|s| s.eq_ignore_ascii_case("0x"));
            match (&value, kind) {
                (Json::Int(_) | Json::IntegerText(_), 3) if !hex => Some(value),
                (Json::Int(_) | Json::IntegerText(_), 4) if hex => Some(value),
                (Json::DecimalText(_), 5 | 6) => Some(value),
                _ => None,
            }
        }
        TEXT if !needs_escape(text) => Some(Json::String(text.to_owned())),
        8 | 9 => Parser::new(text, kind == 9)
            .string_body(None)
            .ok()
            .map(Json::String),
        RAW => Some(Json::String(text.to_owned())),
        _ => None,
    }
}

struct Container {
    end: usize,
    value: Json,
    label: Option<String>,
}
impl Container {
    fn needs_label(&self) -> bool {
        matches!(self.value, Json::Object(_)) && self.label.is_none()
    }
    fn push(&mut self, v: Json) -> bool {
        match &mut self.value {
            Json::Array(items) => items.push(v),
            Json::Object(items) => {
                if let Some(label) = self.label.take() {
                    items.push((label, v));
                } else if let Json::String(label) = v {
                    self.label = Some(label);
                } else {
                    return false;
                }
            }
            _ => unreachable!(),
        }
        true
    }
}
/// Error positions in binary input are one-based byte offsets.
pub(super) fn decode(bytes: &[u8]) -> Result<Json, usize> {
    if !looks_like(bytes) {
        return Err(1);
    }
    let mut stack: Vec<Container> = Vec::new();
    let mut cursor = 0;
    loop {
        let limit = stack.last().map_or(bytes.len(), |c| c.end);
        let v = if cursor == limit {
            let done = stack.pop().ok_or(cursor + 1)?;
            if done.label.is_some() {
                return Err(cursor + 1);
            }
            done.value
        } else {
            let (kind, offset, span) = element(&bytes[cursor..limit]).ok_or(cursor + 1)?;
            if stack.last().is_some_and(Container::needs_label) && !(TEXT..=RAW).contains(&kind) {
                return Err(cursor + 1);
            }
            let end = cursor + span;
            cursor += offset;
            if kind == ARRAY || kind == OBJECT {
                if stack.len() >= super::MAX_DEPTH {
                    return Err(cursor);
                }
                let value = if kind == ARRAY {
                    Json::Array(Vec::new())
                } else {
                    Json::Object(Vec::new())
                };
                stack.push(Container {
                    end,
                    value,
                    label: None,
                });
                continue;
            }
            let parsed = scalar(kind, &bytes[cursor..end]).ok_or(cursor + 1)?;
            cursor = end;
            parsed
        };
        let Some(parent) = stack.last_mut() else {
            return Ok(v);
        };
        if !parent.push(v) {
            return Err(cursor + 1);
        }
    }
}

fn needs_escape(text: &str) -> bool {
    text.bytes().any(|b| b < 32 || matches!(b, b'"' | b'\\'))
}
pub(super) fn header_len(size: usize) -> usize {
    match size {
        0..=11 => 1,
        12..=255 => 2,
        256..=65535 => 3,
        _ if u32::try_from(size).is_ok() => 5,
        _ => 9,
    }
}
fn header(out: &mut [u8], kind: u8, len: usize) {
    let n = out.len() - 1;
    let size = match n {
        0 => len as u8,
        1 => 12,
        2 => 13,
        4 => 14,
        8 => 15,
        _ => unreachable!(),
    };
    out[0] = (size << 4) | kind;
    out[1..].copy_from_slice(&(len as u64).to_be_bytes()[8 - n..]);
}
fn put(out: &mut Vec<u8>, kind: u8, data: &[u8]) {
    let start = out.len();
    out.resize(start + header_len(data.len()), 0);
    header(&mut out[start..], kind, data.len());
    out.extend_from_slice(data);
}
pub(super) fn put_text(out: &mut Vec<u8>, text: &str) {
    put(
        out,
        if needs_escape(text) { RAW } else { TEXT },
        text.as_bytes(),
    );
}
/// The caller reserves one byte at start. Widen it only when necessary.
pub(super) fn close(out: &mut Vec<u8>, start: usize, object: bool) {
    let n = out.len() - start - 1;
    let h = header_len(n);
    if h > 1 {
        let end = out.len();
        out.resize(end + h - 1, 0);
        out.copy_within(start + 1..end, start + h);
    }
    header(
        &mut out[start..start + h],
        if object { OBJECT } else { ARRAY },
        n,
    );
}
pub(super) fn write(out: &mut Vec<u8>, json: &Json) {
    match json {
        Json::Null => out.push(0),
        Json::Bool(b) => out.push(if *b { 1 } else { 2 }),
        Json::Int(n) => put(out, 3, n.to_string().as_bytes()),
        Json::IntegerText(text) => put(out, 3, text.as_bytes()),
        Json::DecimalText(text) => put(out, 5, text.as_bytes()),
        Json::Real(n) if n.is_nan() => out.push(0),
        Json::Real(n) => put(out, 5, real_text(*n).as_bytes()),
        Json::String(t) => put_text(out, t),
        Json::Array(items) => {
            let at = out.len();
            out.push(0);
            for item in items {
                write(out, item);
            }
            close(out, at, false);
        }
        Json::Object(items) => {
            let at = out.len();
            out.push(0);
            for (label, item) in items {
                put_text(out, label);
                write(out, item);
            }
            close(out, at, true);
        }
    }
}
