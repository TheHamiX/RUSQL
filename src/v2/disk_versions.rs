//! Commit-sequence versioned row and index records.
//!
//! Each logical row and index entry keeps one ordered value containing its
//! version chain, keyed by commit sequence. Readers select the newest live
//! version at or below their pinned commit sequence. Versions older than the
//! oldest live snapshot are discarded on write and by the commit GC pass.
use super::*;

pub(super) const MVCC_MARKER: &[u8] = b"m1";
pub(super) const EMPTY: &[u8] = &[];
const VERSION_MAGIC: &[u8; 4] = b"MVC1";

#[derive(Clone, Copy)]
pub(super) struct Versioning {
    pub seq: u64,
    pub watermark: u64,
}
impl Versioning {
    /// Build version tags for an explicit final commit sequence. Writers that
    /// stage on an older base pass the sequence reserved at publication time;
    /// the single-writer transaction passes its `DiskTxn::sequence()`.
    pub(super) fn new(seq: u64, oldest_pinned: Option<u64>) -> Self {
        Self {
            seq,
            watermark: oldest_pinned.map_or(seq, |old| old.min(seq)),
        }
    }
}

pub(super) fn mvcc_marker_key() -> Vec<Value> {
    vec![Value::Integer(5)]
}
pub(super) fn history_marker_key() -> Vec<Value> {
    vec![Value::Integer(6)]
}

fn corrupt(message: &str) -> crate::Error {
    sql_error(message)
}

/// Walk every stored version in ascending commit-sequence order.
fn walk<'a>(
    bytes: &'a [u8],
    mut visit: impl FnMut(u64, Option<&'a [u8]>) -> crate::Result<()>,
) -> crate::Result<()> {
    if bytes.len() < 8 || &bytes[..4] != VERSION_MAGIC {
        return Err(corrupt("invalid disk version record"));
    }
    let count = u32::from_le_bytes(bytes[4..8].try_into().expect("four bytes")) as usize;
    if count == 0 || count > (bytes.len() - 8) / 9 {
        return Err(corrupt("invalid disk version count"));
    }
    let mut cursor = 8usize;
    let mut previous = 0u64;
    for _ in 0..count {
        if bytes.len().saturating_sub(cursor) < 9 {
            return Err(corrupt("truncated disk version header"));
        }
        let sequence = u64::from_le_bytes(
            bytes[cursor..cursor + 8]
                .try_into()
                .expect("eight bytes"),
        );
        cursor += 8;
        let kind = bytes[cursor];
        cursor += 1;
        if sequence == 0 || sequence <= previous {
            return Err(corrupt("nonmonotonic disk version sequence"));
        }
        previous = sequence;
        match kind {
            0 => visit(sequence, None)?,
            1 => {
                if bytes.len().saturating_sub(cursor) < 8 {
                    return Err(corrupt("truncated disk version length"));
                }
                let len = u64::from_le_bytes(
                    bytes[cursor..cursor + 8]
                        .try_into()
                        .expect("eight bytes"),
                );
                cursor += 8;
                let len = usize::try_from(len)
                    .ok()
                    .filter(|&len| len <= bytes.len().saturating_sub(cursor))
                    .ok_or_else(|| corrupt("disk version payload exceeds record"))?;
                let payload = &bytes[cursor..cursor + len];
                cursor += len;
                visit(sequence, Some(payload))?;
            }
            _ => return Err(corrupt("invalid disk version kind")),
        }
    }
    if cursor != bytes.len() {
        return Err(corrupt("trailing disk version bytes"));
    }
    Ok(())
}

/// Latest live payload whose commit sequence is at or below `sequence`.
pub(super) fn visible_payload(bytes: &[u8], sequence: u64) -> crate::Result<Option<&[u8]>> {
    let mut chosen: Option<Option<&[u8]>> = None;
    walk(bytes, |version, payload| {
        if version <= sequence {
            chosen = Some(payload);
        }
        Ok(())
    })?;
    Ok(chosen.flatten())
}

/// Check every stored version and validate its live payload. No version may
/// exceed the requesting snapshot's commit sequence.
pub(super) fn validate_record(
    bytes: &[u8],
    max_sequence: u64,
    mut check: impl FnMut(&[u8]) -> crate::Result<()>,
) -> crate::Result<()> {
    walk(bytes, |sequence, payload| {
        if sequence > max_sequence {
            return Err(corrupt("disk version sequence exceeds snapshot"));
        }
        if let Some(payload) = payload {
            check(payload)?;
        }
        Ok(())
    })
}

pub(super) fn decode_row_value(
    raw: Option<&[u8]>,
    versioned: bool,
    sequence: u64,
) -> crate::Result<Option<Row>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let payload = if versioned {
        match visible_payload(raw, sequence)? {
            Some(payload) => payload,
            None => return Ok(None),
        }
    } else {
        raw
    };
    Ok(Some(decode_row(payload)?))
}

pub(super) fn index_live(raw: &[u8], versioned: bool, sequence: u64) -> crate::Result<bool> {
    if versioned {
        Ok(visible_payload(raw, sequence)?.is_some())
    } else {
        Ok(true)
    }
}

fn entries(bytes: &[u8]) -> crate::Result<Vec<(u64, Option<&[u8]>)>> {
    let mut out = Vec::new();
    walk(bytes, |sequence, payload| {
        out.push((sequence, payload));
        Ok(())
    })?;
    Ok(out)
}

fn encode_entries(entries: &[(u64, Option<&[u8]>)]) -> crate::Result<Vec<u8>> {
    if entries.is_empty() || entries.len() > u32::MAX as usize {
        return Err(corrupt("invalid disk version count"));
    }
    let mut out = Vec::with_capacity(
        8 + entries
            .iter()
            .map(|(_, payload)| {
                25 + match payload {
                    Some(payload) => payload.len(),
                    None => 0,
                }
            })
            .sum::<usize>(),
    );
    out.extend_from_slice(VERSION_MAGIC);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (sequence, payload) in entries {
        out.extend_from_slice(&sequence.to_le_bytes());
        match payload {
            None => out.push(0),
            Some(payload) => {
                out.push(1);
                out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
                out.extend_from_slice(payload);
            }
        }
    }
    Ok(out)
}

/// Drop versions that no snapshot at or above `watermark` can reach.
fn prune<'a>(
    entries: &mut Vec<(u64, Option<&'a [u8]>)>,
    watermark: u64,
) {
    if let Some(base) = entries.iter().rposition(|(version, _)| *version <= watermark) {
        if entries[base].1.is_none() {
            entries.retain(|(version, _)| *version > watermark);
        } else {
            entries.drain(..base);
        }
    }
}

/// Append or replace the version at `versioning.seq` and prune unreachable
/// history. The boolean reports whether more than one version remains.
pub(super) fn append_version(
    existing: Option<&[u8]>,
    versioning: Versioning,
    value: Option<&[u8]>,
) -> crate::Result<(Option<Vec<u8>>, bool)> {
    let mut list = match existing {
        Some(bytes) => entries(bytes)?,
        None => Vec::new(),
    };
    list.retain(|(version, _)| *version != versioning.seq);
    list.push((versioning.seq, value));
    list.sort_by_key(|(version, _)| *version);
    for pair in list.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err(corrupt("duplicate disk version sequence"));
        }
    }
    prune(&mut list, versioning.watermark);
    if list.is_empty() {
        return Ok((None, false));
    }
    let history = list.len() > 1;
    Ok((Some(encode_entries(&list)?), history))
}

pub(super) struct Pruned {
    pub encoded: Option<Vec<u8>>,
    pub history: bool,
    pub changed: bool,
}

pub(super) fn prune_record(bytes: &[u8], watermark: u64) -> crate::Result<Pruned> {
    let mut list = entries(bytes)?;
    prune(&mut list, watermark);
    if list.is_empty() {
        return Ok(Pruned {
            encoded: None,
            history: false,
            changed: true,
        });
    }
    let history = list.len() > 1;
    let encoded = encode_entries(&list)?;
    let changed = encoded.as_slice() != bytes;
    Ok(Pruned {
        encoded: Some(encoded),
        history,
        changed,
    })
}

/// Encode a new live version of a row or index value using the current
/// transaction's commit sequence. Returns `None` when no version remains.
pub(super) fn write_record(
    pages: &mut DiskTxn,
    key: &[Value],
    value: Option<&[u8]>,
    versioning: Versioning,
) -> crate::Result<Option<Vec<u8>>> {
    let existing = pages.get(key).map_err(sql_error)?;
    let (encoded, history) = append_version(existing.as_deref(), versioning, value)?;
    if history {
        note_history(pages)?;
    }
    Ok(encoded)
}

pub(super) fn note_history(pages: &mut DiskTxn) -> crate::Result<()> {
    if pages
        .get(&history_marker_key())
        .map_err(sql_error)?
        .is_none()
    {
        pages
            .put(history_marker_key(), vec![1])
            .map_err(sql_error)?;
    }
    Ok(())
}

/// Wrap one former unversioned value as a live version at `sequence`.
pub(super) fn initial_live(payload: &[u8], sequence: u64) -> crate::Result<Vec<u8>> {
    encode_entries(&[(sequence, Some(payload))])
}
