//! Row-level delta frames carried by the disk journal.
//!
//! A `DPR2` payload starts with the same root descriptor fields as `DPR1` and
//! appends a sorted list of logical record changes (key plus new value or a
//! tombstone). Transactions with too many changed keys or a value that would
//! exceed the frame budget fall back to a plain `DPR1` root record, which old
//! readers and verifiers continue to accept.

use crate::storage::pager::PagerRoot;
use crate::Value;

const FRAME_MAGIC: &[u8; 4] = b"DPR2";
const HEADER_BYTES: usize = 48;

pub(crate) fn encode(root: PagerRoot, deltas: &[(Vec<Value>, Option<Vec<u8>>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_BYTES + deltas.len() * 32);
    out.extend_from_slice(FRAME_MAGIC);
    out.extend_from_slice(&root.id);
    out.extend_from_slice(&root.root.to_le_bytes());
    out.extend_from_slice(&root.generation.to_le_bytes());
    out.extend_from_slice(&root.lsn.to_le_bytes());
    out.extend_from_slice(&(deltas.len() as u32).to_le_bytes());
    for (key, value) in deltas {
        let key = encode_key(key);
        out.push(u8::from(value.is_some()));
        out.extend_from_slice(&(key.len() as u32).to_le_bytes());
        out.extend_from_slice(&key);
        if let Some(value) = value {
            out.extend_from_slice(&(value.len() as u32).to_le_bytes());
            out.extend_from_slice(value);
        }
    }
    out
}

pub(crate) fn encoded_key_len(key: &[Value]) -> usize {
    let mut len = 4usize;
    for value in key {
        len = len.saturating_add(4).saturating_add(value.encode().len());
    }
    len
}

fn encode_key(key: &[Value]) -> Vec<u8> {
    let mut out = Vec::with_capacity(encoded_key_len(key));
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    for value in key {
        let encoded = value.encode();
        out.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        out.extend_from_slice(encoded.as_bytes());
    }
    out
}

fn decode_key(bytes: &[u8]) -> Result<Vec<Value>, &'static str> {
    if bytes.len() < 4 {
        return Err("truncated delta key");
    }
    let arity = u32::from_le_bytes(bytes[..4].try_into().expect("four bytes")) as usize;
    if arity > bytes.len() / 4 {
        return Err("invalid delta key arity");
    }
    let mut at = 4usize;
    let mut key = Vec::with_capacity(arity);
    for _ in 0..arity {
        if bytes.len().saturating_sub(at) < 4 {
            return Err("truncated delta key part");
        }
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes")) as usize;
        at += 4;
        if len > bytes.len().saturating_sub(at) {
            return Err("delta key part exceeds frame");
        }
        let text =
            std::str::from_utf8(&bytes[at..at + len]).map_err(|_| "invalid delta key UTF-8")?;
        let value = Value::decode(text).map_err(|_| "invalid delta key value")?;
        at += len;
        key.push(value);
    }
    if at != bytes.len() {
        return Err("trailing delta key bytes");
    }
    Ok(key)
}

/// Validate a complete `DPR2` payload without allocating decoded values beyond
/// one key at a time. The root fields themselves are checked by the caller.
pub(crate) fn validate(bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.len() < HEADER_BYTES || &bytes[..4] != FRAME_MAGIC {
        return Err("not a row-delta frame");
    }
    let count = u32::from_le_bytes(bytes[44..48].try_into().expect("four bytes")) as usize;
    if count > bytes.len() / 9 {
        return Err("invalid delta count");
    }
    let mut at = HEADER_BYTES;
    let mut previous: Option<Vec<Value>> = None;
    for _ in 0..count {
        if bytes.len().saturating_sub(at) < 5 {
            return Err("truncated delta entry");
        }
        let kind = bytes[at];
        at += 1;
        if kind > 1 {
            return Err("invalid delta kind");
        }
        let key_len =
            u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes")) as usize;
        at += 4;
        if key_len > bytes.len().saturating_sub(at) {
            return Err("delta key exceeds frame");
        }
        let key = decode_key(&bytes[at..at + key_len])?;
        at += key_len;
        if previous.as_ref().is_some_and(|prior| prior >= &key) {
            return Err("unordered or duplicate delta keys");
        }
        previous = Some(key);
        if kind == 1 {
            if bytes.len().saturating_sub(at) < 4 {
                return Err("truncated delta value length");
            }
            let len =
                u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes")) as usize;
            at += 4;
            if len > bytes.len().saturating_sub(at) {
                return Err("delta value exceeds frame");
            }
            at += len;
        }
    }
    if at != bytes.len() {
        return Err("trailing delta frame bytes");
    }
    Ok(())
}
