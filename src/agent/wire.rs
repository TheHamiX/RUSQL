//! Strict message framing and lossless conversion between SQL and JSON values.
use super::*;
use crate::value::{decode_hex, encode_hex};
use std::collections::HashSet;

pub(super) const MAX_INPUT: usize = 256 * 1024;
const SAFE_INTEGER: i64 = (1 << 53) - 1;

pub(super) fn object<const N: usize>(fields: [(&str, Json); N]) -> Json {
    Json::Object(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
}
pub(super) fn string(s: impl Into<String>) -> Json {
    Json::String(s.into())
}
pub(super) fn strings(values: &[String]) -> Json {
    Json::Array(values.iter().map(string).collect())
}
pub(super) fn number(n: usize) -> Json {
    Json::Int(n as i64)
}
pub(super) type Fields<'a> = &'a [(String, Json)];
pub(super) fn fields(value: &Json) -> Reply<Fields<'_>> {
    match value {
        Json::Object(v) => Ok(v),
        _ => Err(invalid("expected an object")),
    }
}
pub(super) fn get<'a>(items: Fields<'a>, key: &str) -> Option<&'a Json> {
    items.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}
pub(super) fn only(items: Fields<'_>, allowed: &[&str]) -> Reply<()> {
    if let Some((key, _)) = items
        .iter()
        .find(|(key, _)| !allowed.contains(&key.as_str()))
    {
        return Err(invalid(format!("unknown field: {key}")));
    }
    Ok(())
}
pub(super) fn text<'a>(items: Fields<'a>, key: &str) -> Reply<&'a str> {
    match get(items, key) {
        Some(Json::String(s)) if !s.is_empty() => Ok(s),
        _ => Err(invalid(format!("{key} must be a nonempty string"))),
    }
}
pub(super) fn positive(items: Fields<'_>, key: &str, cap: usize) -> Reply<usize> {
    match get(items, key) {
        None => Ok(cap),
        Some(Json::Int(i)) if *i > 0 && (*i as u64) <= cap as u64 => Ok(*i as usize),
        _ => Err(invalid(format!("{key} must be an integer from 1 to {cap}"))),
    }
}
pub(super) fn parse(line: &str) -> Reply<Json> {
    fn unambiguous(item: &Json) -> bool {
        match item {
            Json::Object(entries) => {
                let mut seen = HashSet::new();
                entries
                    .iter()
                    .all(|(k, v)| seen.insert(k) && unambiguous(v))
            }
            Json::Array(items) => items.iter().all(unambiguous),
            _ => true,
        }
    }
    if line.len() > MAX_INPUT {
        return Err(limit("request exceeds 256 KiB"));
    }
    let value = crate::json::parse_message(line)
        .ok_or_else(|| Failure::new("invalid_json", "invalid JSON or nesting over 32 levels"))?;
    if !unambiguous(&value) {
        return Err(invalid("duplicate object key"));
    }
    Ok(value)
}

pub(super) fn valid_id(id: &Json) -> bool {
    matches!(id, Json::Int(_)) || matches!(id, Json::String(s) if s.len()<=128)
}

pub(super) fn sql_value(v: &Json) -> Reply<Value> {
    match v {
        Json::Null => Ok(Value::Null),
        Json::Bool(b) => Ok(Value::Boolean(*b)),
        Json::Int(i) => Ok(Value::Integer(*i)),
        Json::IntegerText(s) if s == "-0" => Ok(Value::Integer(0)),
        Json::DecimalText(s) => s
            .parse::<f64>()
            .ok()
            .filter(|x| x.is_finite())
            .map(Value::Real)
            .ok_or_else(|| invalid("REAL parameter must be finite")),
        Json::String(s) => Ok(Value::Text(s.clone())),
        Json::Object(items) if items.len() == 1 => match (&*items[0].0, &items[0].1) {
            ("blob", Json::String(s)) => decode_hex(s)
                .map(Value::Blob)
                .map_err(|e| invalid(e.message)),
            ("integer", Json::String(s)) => s
                .parse()
                .map(Value::Integer)
                .map_err(|_| invalid("invalid signed 64-bit integer")),
            _ => Err(invalid("expected a blob or integer tag")),
        },
        _ => Err(invalid(
            "expected a scalar SQL parameter, tagged integer or hex blob",
        )),
    }
}
pub(super) fn json_value(v: &Value) -> Reply<Json> {
    Ok(match v {
        Value::Null => Json::Null,
        Value::Boolean(b) => Json::Bool(*b),
        Value::Integer(i) if (-SAFE_INTEGER..=SAFE_INTEGER).contains(i) => Json::Int(*i),
        Value::Integer(i) => object([("integer", string(i.to_string()))]),
        Value::Real(x) if x.is_finite() => Json::Real(*x),
        Value::Real(_) => {
            return Err(Failure::new(
                "unsupported_value",
                "cannot encode a nonfinite REAL",
            ))
        }
        Value::Text(s) => string(s),
        Value::Blob(b) => object([("blob", string(encode_hex(b)))]),
    })
}

pub(super) enum Parameters<'a> {
    Positional(Vec<Value>),
    Named(Vec<(&'a str, Value)>),
}
impl<'a> Parameters<'a> {
    pub(super) fn parse(items: Fields<'a>) -> Reply<Self> {
        Self::values(get(items, "params"))
    }
    pub(super) fn values(source: Option<&'a Json>) -> Reply<Self> {
        match source {
            None => Ok(Self::Positional(Vec::new())),
            Some(Json::Array(data)) => Ok(Self::Positional(
                data.iter().map(sql_value).collect::<Reply<_>>()?,
            )),
            Some(Json::Object(data)) => Ok(Self::Named(
                data.iter()
                    .map(|(k, v)| Ok((k.as_str(), sql_value(v)?)))
                    .collect::<Reply<_>>()?,
            )),
            _ => Err(invalid("params must be an array or a named object")),
        }
    }
}

/// Read at most one frame, discarding the remainder of an oversized line
/// before returning a single error. The next line is a fresh request.
pub(super) fn frame(input: &mut impl std::io::BufRead, buf: &mut Vec<u8>) -> std::io::Result<bool> {
    buf.clear();
    loop {
        let data = input.fill_buf()?;
        if data.is_empty() {
            return Ok(!buf.is_empty());
        }
        let end = data.iter().position(|b| *b == b'\n');
        let n = end.unwrap_or(data.len());
        let keep = n.min((MAX_INPUT + 1).saturating_sub(buf.len()));
        buf.extend_from_slice(&data[..keep]);
        input.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(true);
        }
    }
}

pub(super) fn read_message(
    input: &mut impl BufRead,
    buf: &mut Vec<u8>,
) -> io::Result<Option<Reply<Json>>> {
    if !frame(input, buf)? {
        return Ok(None);
    }
    let message = if buf.len() > MAX_INPUT {
        Err(limit("request exceeds 256 KiB"))
    } else {
        std::str::from_utf8(buf)
            .map_err(|_| Failure::new("invalid_json", "expected UTF-8"))
            .and_then(parse)
    };
    Ok(Some(message))
}
