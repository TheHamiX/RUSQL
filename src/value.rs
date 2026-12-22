//! Runtime values, SQL data types, coercion and a stable on-disk encoding.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

use crate::error::{Error, Result};

/// One row of a table.
pub type Row = Vec<Value>;

/// A SQL value. There is exactly one null per SQL dialect: `Value::Null`.
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Boolean(bool),
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// The declared type of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Integer,
    Real,
    Text,
    Boolean,
    Blob,
}

impl DataType {
    /// Accept the usual aliases people type (`INT`, `VARCHAR`, `BOOL`, ...).
    pub fn from_name(name: &str) -> Option<DataType> {
        match name.to_ascii_lowercase().as_str() {
            "integer" | "int" | "bigint" | "smallint" | "tinyint" => Some(DataType::Integer),
            "real" | "float" | "double" | "numeric" | "decimal" => Some(DataType::Real),
            "text" | "varchar" | "char" | "string" | "varchar2" | "clob" => Some(DataType::Text),
            "blob" => Some(DataType::Blob),
            "boolean" | "bool" => Some(DataType::Boolean),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            DataType::Integer => "INTEGER",
            DataType::Real => "REAL",
            DataType::Text => "TEXT",
            DataType::Boolean => "BOOLEAN",
            DataType::Blob => "BLOB",
        }
    }
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Boolean(_) => "BOOLEAN",
            Value::Integer(_) => "INTEGER",
            Value::Real(_) => "REAL",
            Value::Text(_) => "TEXT",
            Value::Blob(_) => "BLOB",
        }
    }

    /// Bytes this value contributes to `QueryLimits::max_intermediate_bytes`.
    /// Fixed-width scalars count their payload; text and blobs count their
    /// contents. Shared table/column names and per-value overhead are excluded.
    pub(crate) fn payload_bytes(&self) -> usize {
        match self {
            Value::Null => 0,
            Value::Boolean(_) => 1,
            Value::Integer(_) | Value::Real(_) => 8,
            Value::Text(s) => s.len(),
            Value::Blob(b) => b.len(),
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Integer(i) => Some(*i),
            Value::Boolean(b) => Some(if *b { 1 } else { 0 }),
            Value::Real(r) if r.fract() == 0.0 => real_to_i64(*r),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Integer(i) => Some(*i as f64),
            Value::Real(r) => Some(*r),
            Value::Boolean(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }

    /// Diagnostic text (NULL -> ""); BLOB rendering is not an implicit SQL cast.
    pub fn to_text(&self) -> String {
        match self {
            Value::Null => String::new(),
            Value::Boolean(b) => {
                if *b {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            Value::Integer(i) => i.to_string(),
            Value::Real(f) => format_real(*f),
            Value::Text(s) => s.clone(),
            Value::Blob(bytes) => format!("X'{}'", encode_hex(bytes).to_ascii_uppercase()),
        }
    }

    /// Human readable form used by the shell (NULL is printed as `NULL`).
    pub fn to_display(&self) -> String {
        match self {
            Value::Null => "NULL".to_string(),
            other => other.to_text(),
        }
    }

    /// Convert this value to the declared column type, following SQL-ish rules.
    pub fn coerce_to(&self, ty: DataType) -> Result<Value> {
        if self.is_null() {
            return Ok(Value::Null);
        }
        if matches!(self, Value::Blob(_)) && ty != DataType::Blob {
            return Err(Error::new(format!("cannot convert BLOB to {}", ty.name())));
        }
        match ty {
            DataType::Blob => match self {
                Value::Blob(_) => Ok(self.clone()),
                _ => Err(Error::new("BLOB assignment requires BLOB or NULL")),
            },
            DataType::Integer => match self {
                Value::Integer(_) => Ok(self.clone()),
                Value::Boolean(b) => Ok(Value::Integer(if *b { 1 } else { 0 })),
                Value::Real(r) => real_to_i64(r.trunc())
                    .map(Value::Integer)
                    .ok_or_else(|| Error::new("REAL is outside the INTEGER range")),
                Value::Text(s) => s
                    .trim()
                    .parse::<i64>()
                    .map(Value::Integer)
                    .map_err(|_| Error::new(format!("cannot convert '{s}' to INTEGER"))),
                Value::Blob(_) => Err(Error::new("cannot convert BLOB")),
                Value::Null => Ok(Value::Null),
            },
            DataType::Real => match self {
                Value::Real(_) => Ok(self.clone()),
                Value::Integer(i) => Ok(Value::Real(*i as f64)),
                Value::Boolean(b) => Ok(Value::Real(if *b { 1.0 } else { 0.0 })),
                Value::Text(s) => s
                    .trim()
                    .parse::<f64>()
                    .map(Value::Real)
                    .map_err(|_| Error::new(format!("cannot convert '{s}' to REAL"))),
                Value::Blob(_) => Err(Error::new("cannot convert BLOB")),
                Value::Null => Ok(Value::Null),
            },
            DataType::Text => Ok(Value::Text(self.to_text())),
            DataType::Boolean => match self {
                Value::Boolean(_) => Ok(self.clone()),
                Value::Integer(i) => Ok(Value::Boolean(*i != 0)),
                Value::Real(r) => Ok(Value::Boolean(*r != 0.0)),
                Value::Text(s) => match s.to_ascii_lowercase().as_str() {
                    "true" | "t" | "yes" | "y" | "1" => Ok(Value::Boolean(true)),
                    "false" | "f" | "no" | "n" | "0" => Ok(Value::Boolean(false)),
                    _ => Err(Error::new(format!("cannot convert '{s}' to BOOLEAN"))),
                },
                Value::Blob(_) => Err(Error::new("cannot convert BLOB")),
                Value::Null => Ok(Value::Null),
            },
        }
    }

    /// Explicit SQL CAST; binary/text conversions validate UTF-8.
    pub fn cast_to(&self, ty: DataType) -> Result<Value> {
        match (self, ty) {
            (Value::Text(text), DataType::Blob) => Ok(Value::Blob(text.as_bytes().to_vec())),
            (Value::Blob(bytes), DataType::Text) => String::from_utf8(bytes.clone())
                .map(Value::Text)
                .map_err(|_| Error::new("BLOB is not valid UTF-8")),
            _ => self.coerce_to(ty),
        }
    }

    /// Size of the stable storage field without allocating escaped text or hex.
    pub(crate) fn encoded_len(&self) -> usize {
        match self {
            Value::Null => 1,
            Value::Boolean(_) => 2,
            Value::Integer(i) => {
                2 + usize::from(*i < 0) + i.unsigned_abs().checked_ilog10().unwrap_or(0) as usize
            }
            Value::Real(_) => 17,
            Value::Text(s) => {
                1 + s.len()
                    + s.bytes()
                        .filter(|b| matches!(b, b'\\' | b'\t' | b'\n' | b'\r'))
                        .count()
            }
            Value::Blob(b) => 1 + 2 * b.len(),
        }
    }

    /// Stable single-field encoding (no tabs/newlines inside) for the storage file.
    pub fn encode(&self) -> String {
        match self {
            Value::Null => "~".to_string(),
            Value::Boolean(b) => format!("b{}", if *b { 1 } else { 0 }),
            Value::Integer(i) => format!("i{i}"),
            Value::Real(f) => format!("r{:016x}", f.to_bits()),
            Value::Text(s) => format!("t{}", escape_text(s)),
            Value::Blob(bytes) => format!("x{}", encode_hex(bytes)),
        }
    }

    pub fn decode(s: &str) -> Result<Value> {
        let tag = s
            .chars()
            .next()
            .ok_or_else(|| Error::new("empty encoded value"))?;
        // The tag is the first character, so its byte length is a valid slice
        // boundary: decoding needs no intermediate copy of the payload.
        let rest = &s[tag.len_utf8()..];
        match tag {
            '~' if rest.is_empty() => Ok(Value::Null),
            'b' if rest == "0" || rest == "1" => Ok(Value::Boolean(rest == "1")),
            'i' => rest
                .parse::<i64>()
                .map(Value::Integer)
                .map_err(|_| Error::new(format!("bad integer encoding: {s}"))),
            'r' if rest.len() == 16 && rest.bytes().all(|c| c.is_ascii_hexdigit()) => {
                u64::from_str_radix(rest, 16)
                    .map(|bits| Value::Real(f64::from_bits(bits)))
                    .map_err(|_| Error::new(format!("bad real encoding: {s}")))
            }
            'x' => decode_hex(rest).map(Value::Blob),
            't' => unescape_text(rest).map(Value::Text),
            _ => Err(Error::new(format!("bad value encoding: {s}"))),
        }
    }
}

/// Rust's float-to-int cast saturates. Reject values outside the representable
/// interval explicitly; i64::MAX rounds up to 2^63 when converted to f64.
fn real_to_i64(value: f64) -> Option<i64> {
    if value.is_finite() && value >= i64::MIN as f64 && value < -(i64::MIN as f64) {
        Some(value as i64)
    } else {
        None
    }
}

fn format_real(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{f:.1}")
    } else {
        format!("{f}")
    }
}

fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

fn unescape_text(s: &str) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(_) => return Err(Error::new("invalid text escape in encoded value")),
                None => return Err(Error::new("unfinished text escape in encoded value")),
            }
        } else if matches!(c, '\t' | '\n' | '\r') {
            return Err(Error::new("unescaped control character in encoded value"));
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

/// Compare without rounding an integer to f64: adjacent large integers must
/// remain distinct even when they would have the same floating representation.
fn compare_integer_real(integer: i64, real: f64) -> Ordering {
    if real.is_nan() || real >= -(i64::MIN as f64) {
        return Ordering::Less;
    }
    if real < i64::MIN as f64 {
        return Ordering::Greater;
    }
    let truncated = real as i64;
    match integer.cmp(&truncated) {
        Ordering::Equal => 0.0f64.partial_cmp(&real.fract()).unwrap_or(Ordering::Equal),
        other => other,
    }
}

/// A stable numeric order for BTreeMap/SQL grouping: signed zeros compare equal,
/// and all NaN payloads form a single value ordered after positive infinity.
fn compare_reals(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.partial_cmp(&b).expect("non-NaN numbers are comparable"),
    }
}

fn type_rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Boolean(_) => 1,
        Value::Integer(_) | Value::Real(_) => 2,
        Value::Text(_) => 3,
        Value::Blob(_) => 4,
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Value {}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        use Value::*;
        match (self, other) {
            (Null, Null) => Ordering::Equal,
            (Boolean(a), Boolean(b)) => a.cmp(b),
            (Integer(a), Integer(b)) => a.cmp(b),
            (Real(a), Real(b)) => compare_reals(*a, *b),
            (Integer(a), Real(b)) => compare_integer_real(*a, *b),
            (Real(a), Integer(b)) => compare_integer_real(*b, *a).reverse(),
            (Text(a), Text(b)) => a.cmp(b),
            (Blob(a), Blob(b)) => a.cmp(b),
            _ => type_rank(self).cmp(&type_rank(other)),
        }
    }
}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Value::Null => 0u8.hash(state),
            Value::Boolean(b) => {
                1u8.hash(state);
                b.hash(state);
            }
            Value::Integer(i) => {
                2u8.hash(state);
                0u8.hash(state);
                i.hash(state);
            }
            Value::Real(f) => {
                2u8.hash(state);
                if let Some(i) = self.as_i64() {
                    0u8.hash(state);
                    i.hash(state);
                } else {
                    1u8.hash(state);
                    if f.is_nan() {
                        0x7ff8_0000_0000_0000u64.hash(state);
                    } else {
                        f.to_bits().hash(state);
                    }
                }
            }
            Value::Blob(bytes) => {
                4u8.hash(state);
                bytes.hash(state);
            }
            Value::Text(s) => {
                3u8.hash(state);
                s.hash(state);
            }
        }
    }
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 15) as usize] as char);
    }
    text
}

pub(crate) fn decode_hex(text: &str) -> Result<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::new(
            "BLOB requires an even number of hexadecimal digits",
        ));
    }
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digit = |b: u8| {
                if b.is_ascii_digit() {
                    b - b'0'
                } else {
                    b.to_ascii_lowercase() - b'a' + 10
                }
            };
            Ok((digit(pair[0]) << 4) | digit(pair[1]))
        })
        .collect()
}

#[cfg(test)]
#[test]
fn encoded_field_sizes_match_legacy_storage_for_index_boundaries() {
    for value in [
        Value::Null,
        Value::Boolean(true),
        Value::Integer(0),
        Value::Integer(-10),
        Value::Integer(i64::MIN),
        Value::Integer(i64::MAX),
        Value::Real(-0.0),
        Value::Real(f64::NAN),
        Value::Blob(vec![0xff; 33]),
        Value::Text("سلام\t\r\n\\x".into()),
    ] {
        assert_eq!(value.encoded_len(), value.encode().len());
    }
}
